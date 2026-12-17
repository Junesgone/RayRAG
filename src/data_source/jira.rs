//! Jira issue data source connector — mirrors RAGFlow `jira/` connector.
//!
//! Supports Jira Cloud (enhanced JQL search `/rest/api/3/search/jql`) and
//! Jira Server/DC (`/rest/api/2/search`), optional comments and attachment
//! downloads, and maps each issue to RAGFlow's Markdown layout.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Jira REST client.
pub struct JiraConnector {
    client: reqwest::Client,
}

impl Default for JiraConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn extract_adf(value: &Value) -> String {
    fn walk(node: &Value, out: &mut Vec<String>) {
        match node {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = map.get("text").and_then(Value::as_str) {
                        out.push(text.to_string());
                    }
                }
                if let Some(content) = map.get("content").and_then(Value::as_array) {
                    for child in content {
                        walk(child, out);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    walk(value, &mut parts);
    parts.join("\n")
}

fn body_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(other) => extract_adf(other).trim().to_string(),
    }
}

fn named(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other
            .get("name")
            .or_else(|| other.get("value"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

impl JiraConnector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .expect("reqwest client"),
        }
    }

    fn get_opt(options: &SourceOptions, key: &str) -> String {
        options
            .extra
            .get(key)
            .map(|value| value.trim().to_string())
            .unwrap_or_default()
    }

    fn base(&self, options: &SourceOptions) -> Result<String> {
        let raw = Self::get_opt(options, "config.base_url");
        let raw = if raw.is_empty() {
            options.url.trim().to_string()
        } else {
            raw
        };
        if raw.is_empty() {
            bail!("jira: base_url is required (config.base_url)");
        }
        Ok(raw.trim_end_matches('/').to_string())
    }

    fn is_cloud(options: &SourceOptions) -> bool {
        Self::get_opt(options, "config.is_cloud") != "false"
    }

    fn scoped_token(options: &SourceOptions) -> bool {
        Self::get_opt(options, "config.scoped_token") == "true"
    }

    fn auth_header(&self, options: &SourceOptions) -> Result<Option<String>> {
        let email = {
            let primary = Self::get_opt(options, "config.credentials.jira_user_email");
            if primary.is_empty() {
                Self::get_opt(options, "config.credentials.jira_username")
            } else {
                primary
            }
        };
        let token = {
            let primary = Self::get_opt(options, "config.credentials.jira_api_token");
            if primary.is_empty() {
                Self::get_opt(options, "config.credentials.jira_password")
            } else {
                primary
            }
        };
        if token.is_empty() {
            bail!(
                "jira: an API token or password is required (config.credentials.jira_api_token / jira_password)"
            );
        }
        if Self::scoped_token(options) || email.is_empty() {
            return Ok(Some(format!("Bearer {token}")));
        }
        Ok(Some(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{email}:{token}"))
        )))
    }

    async fn get_json(&self, options: &SourceOptions, url: &str) -> Result<Value> {
        let auth = self.auth_header(options)?;
        let mut request = self.client.get(url).header("Accept", "application/json");
        if let Some(auth) = auth {
            request = request.header("Authorization", auth);
        }
        let response = request.send().await.context("jira: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "jira",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "jira: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("jira: invalid JSON response")
    }

    fn jql(&self, options: &SourceOptions) -> Result<String> {
        let jql_query = Self::get_opt(options, "config.jql_query");
        let project_key = Self::get_opt(options, "config.project_key");
        let mut clauses = Vec::new();
        if !jql_query.is_empty() {
            clauses.push(format!("({jql_query})"));
        } else if !project_key.is_empty() {
            clauses.push(format!("project = \"{project_key}\""));
        } else {
            bail!("jira: either project_key or jql_query is required");
        }
        let labels = Self::get_opt(options, "config.labels_to_skip");
        let labels: Vec<String> = labels
            .split(',')
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(|label| format!("\"{label}\""))
            .collect();
        if !labels.is_empty() {
            clauses.push(format!("labels NOT IN ({})", labels.join(", ")));
        }
        let mut jql = clauses.join(" AND ");
        if !jql.to_ascii_lowercase().contains("order by") {
            jql.push_str(" ORDER BY updated ASC");
        }
        Ok(jql)
    }

    async fn issues(&self, options: &SourceOptions) -> Result<Vec<Value>> {
        let base = self.base(options)?;
        let jql = self.jql(options)?;
        let mut issues = Vec::new();
        if Self::is_cloud(options) {
            let mut token = String::new();
            let mut guard = 0usize;
            while guard < 100 {
                guard += 1;
                let mut query = vec![
                    ("jql", jql.as_str()),
                    ("maxResults", "100"),
                    ("fields", "*all"),
                    ("expand", "renderedFields"),
                ];
                if !token.is_empty() {
                    query.push(("nextPageToken", token.as_str()));
                }
                let response = self
                    .client
                    .get(format!("{base}/rest/api/3/search/jql"))
                    .query(&query)
                    .header("Accept", "application/json");
                let response = if let Some(auth) = self.auth_header(options)? {
                    response.header("Authorization", auth)
                } else {
                    response
                };
                let response = response.send().await.context("jira: search failed")?;
                let status = response.status();
                let body = crate::common::cmd_timeout::read_body_limited(
                    response,
                    crate::common::cmd_timeout::connector_body_limit_bytes(),
                    "jira",
                )
                .await?;
                if !status.is_success() {
                    bail!(
                        "jira: search returned {}: {}",
                        status.as_u16(),
                        String::from_utf8_lossy(&body)
                            .chars()
                            .take(200)
                            .collect::<String>()
                    );
                }
                let value: Value =
                    serde_json::from_slice(&body).context("jira: invalid search response")?;
                issues.extend(
                    value
                        .get("issues")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                );
                if issues.len() >= options.max_items.max(1) {
                    break;
                }
                token = value
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if token.is_empty() {
                    break;
                }
            }
        } else {
            let mut start_at = 0usize;
            let mut guard = 0usize;
            while guard < 100 {
                guard += 1;
                let start = start_at.to_string();
                let query = [
                    ("jql", jql.as_str()),
                    ("startAt", start.as_str()),
                    ("maxResults", "100"),
                    ("fields", "*all"),
                    ("expand", "renderedFields"),
                ];
                let response = self
                    .client
                    .get(format!("{base}/rest/api/2/search"))
                    .query(&query)
                    .header("Accept", "application/json");
                let response = if let Some(auth) = self.auth_header(options)? {
                    response.header("Authorization", auth)
                } else {
                    response
                };
                let response = response.send().await.context("jira: search failed")?;
                let status = response.status();
                let body = crate::common::cmd_timeout::read_body_limited(
                    response,
                    crate::common::cmd_timeout::connector_body_limit_bytes(),
                    "jira",
                )
                .await?;
                if !status.is_success() {
                    bail!(
                        "jira: search returned {}: {}",
                        status.as_u16(),
                        String::from_utf8_lossy(&body)
                            .chars()
                            .take(200)
                            .collect::<String>()
                    );
                }
                let value: Value =
                    serde_json::from_slice(&body).context("jira: invalid search response")?;
                let page = value
                    .get("issues")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let fetched = page.len();
                issues.extend(page);
                if issues.len() >= options.max_items.max(1) || fetched == 0 {
                    break;
                }
                let total = value.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
                start_at += fetched;
                if total > 0 && start_at >= total {
                    break;
                }
            }
        }
        Ok(issues)
    }

    fn issue_doc(&self, options: &SourceOptions, base: &str, issue: &Value) -> ConnectorDoc {
        let key = issue.get("key").and_then(Value::as_str).unwrap_or_default();
        let fields = issue.get("fields").cloned().unwrap_or(Value::Null);
        let summary = fields
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let description = body_text(fields.get("description"));
        let comments = if Self::get_opt(options, "config.include_comments") != "false" {
            let blacklist: Vec<String> = Self::get_opt(options, "config.comment_email_blacklist")
                .split(',')
                .map(|email| email.trim().to_ascii_lowercase())
                .filter(|email| !email.is_empty())
                .collect();
            fields
                .pointer("/comment/comments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|comment| {
                    let author = comment.get("author").cloned().unwrap_or(Value::Null);
                    let email = author
                        .get("emailAddress")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if !email.is_empty() && blacklist.contains(&email) {
                        return None;
                    }
                    let name = author
                        .get("displayName")
                        .and_then(Value::as_str)
                        .or_else(|| author.get("name").and_then(Value::as_str))
                        .unwrap_or("Unknown");
                    let created = comment
                        .get("created")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown time");
                    let body = body_text(comment.get("body"));
                    if body.is_empty() {
                        None
                    } else {
                        Some(format!("- {name} ({created}):\n{body}"))
                    }
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        } else {
            String::new()
        };
        let attachments = fields
            .get("attachment")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let attachments_text = attachments
            .iter()
            .filter_map(|attachment| {
                let filename = attachment.get("filename").and_then(Value::as_str)?;
                let size = attachment.get("size").and_then(Value::as_u64).unwrap_or(0);
                let url = attachment
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Some(format!("- {filename} ({size} bytes): {url}"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let user_name = |value: Option<&Value>| -> String {
            value
                .and_then(|user| user.get("displayName"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let user_email = |value: Option<&Value>| -> String {
            value
                .and_then(|user| user.get("emailAddress"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let status = named(fields.get("status"));
        let priority = named(fields.get("priority"));
        let issue_type = named(fields.get("issuetype"));
        let project_name = fields
            .pointer("/project/name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let project_key = fields
            .pointer("/project/key")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| Self::get_opt(options, "config.project_key"));
        let issue_url = format!("{}/browse/{key}", base.trim_end_matches('/'));
        let mut metadata_lines = vec![
            format!("key: {key}"),
            format!("url: {issue_url}"),
            format!("summary: {summary}"),
            format!(
                "status: {}",
                if status.is_empty() {
                    "Unknown"
                } else {
                    status.as_str()
                }
            ),
            format!(
                "priority: {}",
                if priority.is_empty() {
                    "Unspecified"
                } else {
                    priority.as_str()
                }
            ),
            format!(
                "issue_type: {}",
                if issue_type.is_empty() {
                    "Unknown"
                } else {
                    issue_type.as_str()
                }
            ),
            format!("project: {project_name}"),
            format!("project_key: {project_key}"),
        ];
        let reporter_name = user_name(fields.get("reporter"));
        if !reporter_name.is_empty() {
            metadata_lines.push(format!("reporter: {reporter_name}"));
        }
        let reporter_email = user_email(fields.get("reporter"));
        if !reporter_email.is_empty() {
            metadata_lines.push(format!("reporter_email: {reporter_email}"));
        }
        let assignee_name = user_name(fields.get("assignee"));
        if !assignee_name.is_empty() {
            metadata_lines.push(format!("assignee: {assignee_name}"));
        }
        let assignee_email = user_email(fields.get("assignee"));
        if !assignee_email.is_empty() {
            metadata_lines.push(format!("assignee_email: {assignee_email}"));
        }
        if let Some(labels) = fields.get("labels").and_then(Value::as_array) {
            let labels: Vec<&str> = labels.iter().filter_map(Value::as_str).collect();
            if !labels.is_empty() {
                metadata_lines.push(format!("labels: {}", labels.join(", ")));
            }
        }
        let created = fields
            .get("created")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let updated = fields
            .get("updated")
            .and_then(Value::as_str)
            .unwrap_or_default();
        metadata_lines.push(format!("created: {created}"));
        metadata_lines.push(format!("updated: {updated}"));
        let mut sections = vec![
            "---".to_string(),
            metadata_lines.join("\n"),
            "---".to_string(),
            String::new(),
            "## Description".to_string(),
            if description.is_empty() {
                "No description provided.".to_string()
            } else {
                description
            },
        ];
        if !comments.is_empty() {
            sections.push(String::new());
            sections.push("## Comments".into());
            sections.push(comments);
        }
        if !attachments_text.is_empty() {
            sections.push(String::new());
            sections.push("## Attachments".into());
            sections.push(attachments_text);
        }
        let blob = format!("{}\n", sections.join("\n").trim());
        let mut metadata = HashMap::new();
        metadata.insert("key".into(), key.to_string());
        metadata.insert("summary".into(), summary.to_string());
        metadata.insert("status".into(), status);
        metadata.insert("priority".into(), priority);
        metadata.insert("issue_type".into(), issue_type);
        metadata.insert("project".into(), project_name.to_string());
        metadata.insert("web_link".into(), issue_url.clone());
        metadata.insert("doc_type".into(), "Issue".into());
        ConnectorDoc {
            id: issue_url,
            size_bytes: blob.len(),
            blob,
            source: DocumentSource::Jira,
            semantic_identifier: if summary.is_empty() {
                key.to_string()
            } else {
                format!("{key}: {summary}")
            },
            extension: ".md".into(),
            doc_updated_at: updated.to_string(),
            metadata,
            raw_bytes: None,
        }
    }

    async fn attachment_docs(
        &self,
        options: &SourceOptions,
        issue: &Value,
        issue_url: &str,
    ) -> Vec<ConnectorDoc> {
        if Self::get_opt(options, "config.include_attachments") != "true" {
            return Vec::new();
        }
        let limit = Self::get_opt(options, "config.attachment_size_limit")
            .parse::<u64>()
            .unwrap_or(0);
        let key = issue.get("key").and_then(Value::as_str).unwrap_or_default();
        let updated = issue
            .pointer("/fields/updated")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let attachments = issue
            .pointer("/fields/attachment")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut docs = Vec::new();
        for attachment in attachments {
            let id = attachment
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let filename = attachment
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("attachment");
            let size = attachment.get("size").and_then(Value::as_u64).unwrap_or(0);
            if limit > 0 && size > limit {
                continue;
            }
            let url = attachment
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if url.is_empty() {
                continue;
            }
            let mut request = self.client.get(url);
            if let Ok(Some(auth)) = self.auth_header(options) {
                request = request.header("Authorization", auth);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!("jira: attachment {filename} failed: {error:#}");
                    continue;
                }
            };
            let status = response.status();
            let bytes = match crate::common::cmd_timeout::read_body_limited(
                response,
                crate::common::cmd_timeout::connector_body_limit_bytes(),
                "jira",
            )
            .await
            {
                Ok(bytes) if status.is_success() => bytes,
                _ => continue,
            };
            let ext = std::path::Path::new(filename)
                .extension()
                .map(|ext| format!(".{}", ext.to_string_lossy()))
                .unwrap_or_default();
            let mut metadata = HashMap::new();
            metadata.insert("key".into(), key.to_string());
            metadata.insert("attachment_id".into(), id.to_string());
            metadata.insert("filename".into(), filename.to_string());
            metadata.insert("web_link".into(), issue_url.to_string());
            metadata.insert("doc_type".into(), "Attachment".into());
            docs.push(ConnectorDoc {
                id: format!("{issue_url}#attachment-{id}"),
                blob: String::from_utf8_lossy(&bytes).to_string(),
                size_bytes: bytes.len(),
                source: DocumentSource::Jira,
                semantic_identifier: filename.to_string(),
                extension: ext,
                doc_updated_at: updated.clone(),
                metadata,
                raw_bytes: Some(bytes),
            });
        }
        docs
    }

    async fn collect(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let base = self.base(options)?;
        let issues = self.issues(options).await?;
        let mut docs = Vec::new();
        for issue in issues {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            let doc = self.issue_doc(options, &base, &issue);
            let issue_url = doc.id.clone();
            docs.push(doc);
            for attachment in self.attachment_docs(options, &issue, &issue_url).await {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                docs.push(attachment);
            }
        }
        Ok(docs)
    }

    /// Validate credentials and query/project access.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let base = self.base(options)?;
        let auth = self.auth_header(options)?;
        let _ = auth;
        if !Self::get_opt(options, "config.jql_query").is_empty()
            || !Self::get_opt(options, "config.project_key").is_empty()
        {
            let mut probe = (*options).clone();
            probe.max_items = 1;
            let _ = self.issues(&probe).await?;
            return Ok(());
        }
        let version = if Self::is_cloud(options) { "3" } else { "2" };
        let _ = self
            .get_json(options, &format!("{base}/rest/api/{version}/project"))
            .await?;
        Ok(())
    }

    /// List issues and attachments as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.collect(options).await? {
            let key = doc.metadata.get("key").cloned().unwrap_or_default();
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "Jira".into());
            files.push(crate::connectors::RemoteFile {
                id: doc.id,
                name: doc.semantic_identifier,
                path: key,
                extension: doc.extension,
                size_bytes: doc.size_bytes as u64,
                updated_at: doc.doc_updated_at.clone(),
                fingerprint: doc.doc_updated_at,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch issues and attachments as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.collect(options).await
    }
}


