//! Asana data source connector — mirrors RAGFlow `asana_connector.py`.
//!
//! Indexes task attachments from the configured projects (or all projects in
//! the workspace), authenticating with a personal access token (Bearer).

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Asana REST client.
pub struct AsanaConnector {
    client: reqwest::Client,
}

impl Default for AsanaConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl AsanaConnector {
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
        if raw.is_empty() || raw.eq_ignore_ascii_case("https://app.asana.com") {
            "https://app.asana.com/api/1.0".to_string()
        } else if raw.ends_with("/api/1.0") {
            raw.to_string()
        } else {
            format!("{raw}/api/1.0")
        }
    }

    fn token(&self, options: &SourceOptions) -> Result<String> {
        let token = options.token.trim();
        if token.is_empty() {
            bail!("asana: api token is required (config.credentials.asana_api_token_secret)");
        }
        Ok(token.to_string())
    }

    fn workspace(&self, options: &SourceOptions) -> Result<String> {
        let workspace = options.target.trim().trim_matches('/');
        if workspace.is_empty() {
            bail!("asana: workspace id is required (config.asana_workspace_id)");
        }
        Ok(workspace.to_string())
    }

    fn option_list(options: &SourceOptions, key: &str) -> Vec<String> {
        options
            .extra
            .get(key)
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

    async fn get_json(&self, options: &SourceOptions, url: &str) -> Result<Value> {
        let token = self.token(options)?;
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .context("asana: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "asana",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "asana: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("asana: invalid JSON response")
    }

    async fn paginated(&self, options: &SourceOptions, first_url: String) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut url = first_url;
        let mut guard = 0usize;
        while guard < 100 && !url.is_empty() {
            guard += 1;
            let value = self.get_json(options, &url).await?;
            all.extend(
                value
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            if all.len() >= options.max_items.max(1) {
                break;
            }
            let next = value
                .pointer("/next_page/uri")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if next.is_empty() {
                break;
            }
            url = next;
        }
        Ok(all)
    }

    async fn projects(&self, options: &SourceOptions) -> Result<Vec<String>> {
        let configured = Self::option_list(options, "config.asana_project_ids");
        if !configured.is_empty() {
            return Ok(configured);
        }
        let workspace = self.workspace(options)?;
        let base = self.base(options);
        let projects = self
            .paginated(
                options,
                format!(
                    "{base}/workspaces/{workspace}/projects?opt_fields=gid,name,archived,modified_at&limit=100"
                ),
            )
            .await?;
        let mut ids = Vec::new();
        for project in projects {
            if project.get("archived").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(gid) = project.get("gid").and_then(Value::as_str) {
                ids.push(gid.to_string());
            }
        }
        Ok(ids)
    }

    async fn attachments(
        &self,
        options: &SourceOptions,
        project_gid: &str,
    ) -> Result<Vec<(Value, Value)>> {
        let base = self.base(options);
        let tasks = self
            .paginated(
                options,
                format!(
                    "{base}/projects/{project_gid}/tasks?opt_fields=gid,name,modified_at,permalink_url&limit=100"
                ),
            )
            .await?;
        let mut rows = Vec::new();
        for task in tasks {
            let gid = task.get("gid").and_then(Value::as_str).unwrap_or_default();
            if gid.is_empty() {
                continue;
            }
            let items = self
                .paginated(
                    options,
                    format!(
                        "{base}/tasks/{gid}/attachments?opt_fields=gid,name,download_url,size,created_at&limit=100"
                    ),
                )
                .await?;
            for attachment in items {
                rows.push((task.clone(), attachment));
            }
            if rows.len() >= options.max_items.max(1) {
                break;
            }
        }
        Ok(rows)
    }

    async fn download(&self, options: &SourceOptions, url: &str) -> Result<Vec<u8>> {
        let token = self.token(options)?;
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .context("asana: download failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "asana",
        )
        .await?;
        if !status.is_success() {
            bail!("asana: download returned {}", status.as_u16());
        }
        Ok(body)
    }

    /// Validate credentials and workspace access.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let workspace = self.workspace(options)?;
        let base = self.base(options);
        let value = self
            .get_json(
                options,
                &format!("{base}/workspaces/{workspace}?opt_fields=gid,name"),
            )
            .await?;
        if value.get("data").is_none() {
            bail!("asana: workspace response is missing data");
        }
        Ok(())
    }

    /// List task attachments as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for project in self.projects(options).await? {
            if files.len() >= options.max_items.max(1) {
                break;
            }
            for (task, attachment) in self.attachments(options, &project).await? {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let task_gid = task.get("gid").and_then(Value::as_str).unwrap_or_default();
                let attachment_gid = attachment
                    .get("gid")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = attachment
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("attachment");
                let ext = std::path::Path::new(name)
                    .extension()
                    .map(|ext| format!(".{}", ext.to_string_lossy()))
                    .unwrap_or_default();
                let updated = task
                    .get("modified_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut metadata = HashMap::new();
                metadata.insert("type".into(), "Attachment".into());
                metadata.insert("task".into(), task_gid.to_string());
                metadata.insert("project".into(), project.clone());
                metadata.insert(
                    "task_name".into(),
                    task.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                );
                files.push(crate::connectors::RemoteFile {
                    id: format!("asana:{task_gid}:{attachment_gid}"),
                    name: name.to_string(),
                    path: format!("{project}/{task_gid}/{name}"),
                    extension: ext,
                    size_bytes: attachment
                        .get("size")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    updated_at: updated.clone(),
                    fingerprint: updated,
                    metadata,
                });
            }
        }
        Ok(files)
    }

    /// Fetch task attachments as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let mut docs = Vec::new();
        for project in self.projects(options).await? {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            for (task, attachment) in self.attachments(options, &project).await? {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                let task_gid = task.get("gid").and_then(Value::as_str).unwrap_or_default();
                let attachment_gid = attachment
                    .get("gid")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = attachment
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("attachment");
                let url = attachment
                    .get("download_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if url.is_empty() {
                    continue;
                }
                match self.download(options, url).await {
                    Ok(bytes) => {
                        let ext = std::path::Path::new(name)
                            .extension()
                            .map(|ext| format!(".{}", ext.to_string_lossy()))
                            .unwrap_or_default();
                        let updated = task
                            .get("modified_at")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let mut metadata = HashMap::new();
                        metadata.insert("type".into(), "Attachment".into());
                        metadata.insert("task".into(), task_gid.to_string());
                        metadata.insert("project".into(), project.clone());
                        metadata.insert(
                            "task_name".into(),
                            task.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        );
                        metadata.insert(
                            "permalink_url".into(),
                            task.get("permalink_url")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        );
                        docs.push(ConnectorDoc {
                            id: format!("asana:{task_gid}:{attachment_gid}"),
                            blob: String::from_utf8_lossy(&bytes).to_string(),
                            size_bytes: bytes.len(),
                            source: DocumentSource::Asana,
                            semantic_identifier: name.to_string(),
                            extension: ext,
                            doc_updated_at: updated,
                            metadata,
                            raw_bytes: Some(bytes),
                        });
                    }
                    Err(error) => tracing::warn!("asana: skip attachment {name}: {error:#}"),
                }
            }
        }
        Ok(docs)
    }
}


