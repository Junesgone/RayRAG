//! Dropbox data source connector — mirrors RAGFlow `dropbox_connector.py`.
//!
//! Recursively lists folders through the Dropbox API and downloads each file
//! with its content endpoint. Credentials are a Dropbox access token
//! (`Authorization: Bearer`).

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Dropbox API client (access token auth).
pub struct DropboxConnector {
    client: reqwest::Client,
}

impl Default for DropboxConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl DropboxConnector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .expect("reqwest client"),
        }
    }

    fn rpc_base(&self, options: &SourceOptions) -> String {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty() || raw.eq_ignore_ascii_case("https://dropbox.com") {
            "https://api.dropboxapi.com/2".to_string()
        } else if raw.ends_with("/2") {
            raw.to_string()
        } else {
            format!("{raw}/2")
        }
    }

    fn content_base(&self, options: &SourceOptions) -> String {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty() || raw.eq_ignore_ascii_case("https://dropbox.com") {
            "https://content.dropboxapi.com/2".to_string()
        } else if raw.ends_with("/2") {
            raw.to_string()
        } else {
            format!("{raw}/2")
        }
    }

    fn access_token(&self, options: &SourceOptions) -> Result<String> {
        let token = options.token.trim();
        if token.is_empty() {
            bail!("dropbox: access token is required (config.credentials.dropbox_access_token)");
        }
        Ok(token.to_string())
    }

    async fn post_json(&self, options: &SourceOptions, url: &str, body: &Value) -> Result<Value> {
        let token = self.access_token(options)?;
        let response = self
            .client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .json(body)
            .send()
            .await
            .context("dropbox: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "dropbox",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "dropbox: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("dropbox: invalid JSON response")
    }

    async fn list_entries(&self, options: &SourceOptions, limit: usize) -> Result<Vec<Value>> {
        let path = options.target.trim();
        let url = format!("{}/files/list_folder", self.rpc_base(options));
        let mut value = self
            .post_json(
                options,
                &url,
                &json!({
                    "path": path,
                    "recursive": true,
                    "include_deleted": false,
                    "include_non_downloadable_files": false,
                    "limit": 100,
                }),
            )
            .await?;
        let mut files = Vec::new();
        let mut guard = 0usize;
        loop {
            guard += 1;
            for entry in value
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if entry.get(".tag").and_then(Value::as_str) == Some("file") {
                    files.push(entry);
                    if files.len() >= limit.max(1) {
                        return Ok(files);
                    }
                }
            }
            let has_more = value
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_more || guard >= 100 {
                break;
            }
            let cursor = value
                .get("cursor")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if cursor.is_empty() {
                break;
            }
            let url = format!("{}/files/list_folder/continue", self.rpc_base(options));
            value = self
                .post_json(options, &url, &json!({ "cursor": cursor }))
                .await?;
        }
        Ok(files)
    }

    async fn download(&self, options: &SourceOptions, path: &str) -> Result<Vec<u8>> {
        let token = self.access_token(options)?;
        let url = format!("{}/files/download", self.content_base(options));
        let arg = serde_json::to_string(&json!({ "path": path }))?;
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Dropbox-API-Arg", arg)
            .send()
            .await
            .context("dropbox: download failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "dropbox",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "dropbox: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        Ok(body)
    }

    fn entry_path(entry: &Value) -> String {
        entry
            .get("path_display")
            .and_then(Value::as_str)
            .or_else(|| entry.get("path_lower").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string()
    }

    fn entry_extension(name: &str) -> String {
        std::path::Path::new(name)
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy()))
            .unwrap_or_default()
    }

    /// Validate the access token by listing one root entry.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let _ = self.access_token(options)?;
        let url = format!("{}/files/list_folder", self.rpc_base(options));
        let _ = self
            .post_json(options, &url, &json!({ "path": "", "limit": 1 }))
            .await?;
        Ok(())
    }

    /// List files as remote entries for the preview API.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let entries = self.list_entries(options, options.max_items.max(1)).await?;
        let mut files = Vec::new();
        for entry in entries {
            let path = Self::entry_path(&entry);
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if path.is_empty() || name.is_empty() {
                continue;
            }
            let updated = entry
                .get("server_modified")
                .or_else(|| entry.get("client_modified"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let fingerprint = entry
                .get("content_hash")
                .and_then(Value::as_str)
                .or_else(|| entry.get("rev").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .map(|id| format!("dropbox:{id}"))
                .unwrap_or_else(|| format!("dropbox:{path}"));
            let mut metadata = HashMap::new();
            metadata.insert("path".into(), path.clone());
            files.push(crate::connectors::RemoteFile {
                id,
                name: name.clone(),
                path: path.clone(),
                extension: Self::entry_extension(&name),
                size_bytes: entry
                    .get("size")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                updated_at: updated,
                fingerprint,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch all files recursively under the configured folder.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let entries = self.list_entries(options, options.max_items.max(1)).await?;
        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for entry in &entries {
            if let Some(name) = entry.get("name").and_then(Value::as_str) {
                *name_counts.entry(name.to_string()).or_default() += 1;
            }
        }
        let mut docs = Vec::new();
        for entry in entries {
            let path = Self::entry_path(&entry);
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if path.is_empty() || name.is_empty() {
                continue;
            }
            match self.download(options, &path).await {
                Ok(bytes) => {
                    let semantic_identifier = if name_counts.get(&name).copied().unwrap_or(0) <= 1 {
                        name.clone()
                    } else {
                        let relative = path.trim_start_matches('/');
                        if relative.is_empty() {
                            name.clone()
                        } else {
                            relative.replace('/', " / ")
                        }
                    };
                    let id = entry
                        .get("id")
                        .and_then(Value::as_str)
                        .map(|id| format!("dropbox:{id}"))
                        .unwrap_or_else(|| format!("dropbox:{path}"));
                    let updated = entry
                        .get("client_modified")
                        .or_else(|| entry.get("server_modified"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let mut metadata = HashMap::new();
                    metadata.insert("path".into(), path.clone());
                    docs.push(ConnectorDoc {
                        id,
                        blob: String::from_utf8_lossy(&bytes).to_string(),
                        source: DocumentSource::Dropbox,
                        semantic_identifier,
                        extension: Self::entry_extension(&name),
                        doc_updated_at: updated,
                        size_bytes: entry
                            .get("size")
                            .and_then(Value::as_u64)
                            .map(|size| size as usize)
                            .unwrap_or(bytes.len()),
                        metadata,
                        raw_bytes: Some(bytes),
                    });
                }
                Err(error) => tracing::warn!("dropbox: skip file {path}: {error:#}"),
            }
        }
        Ok(docs)
    }
}


