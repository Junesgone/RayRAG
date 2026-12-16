//! Seafile data source connector — mirrors RAGFlow `seafile_connector.py`.
//!
//! Supports account-token (`Token`) access across libraries, a single library
//! or a specific directory, plus library-scoped repo tokens (`Bearer`) via the
//! `/api/v2.1/via-repo-token/` endpoints.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Seafile REST client.
pub struct SeafileConnector {
    client: reqwest::Client,
}

impl Default for SeafileConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl SeafileConnector {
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
            bail!("seafile: seafile_url is required (config.seafile_url)");
        }
        Ok(raw.to_string())
    }

    fn repo_token(options: &SourceOptions) -> Option<String> {
        options
            .extra
            .get("config.credentials.repo_token")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    fn account_token(options: &SourceOptions) -> Option<String> {
        let token = options.token.trim();
        if token.is_empty() {
            None
        } else {
            Some(token.to_string())
        }
    }

    fn headers(
        &self,
        options: &SourceOptions,
        repo_scope: bool,
    ) -> Result<HashMap<String, String>> {
        let mut headers = HashMap::new();
        if repo_scope {
            let token = Self::repo_token(options)
                .ok_or_else(|| anyhow::anyhow!("seafile: repo token is required"))?;
            headers.insert("Authorization".into(), format!("Bearer {token}"));
        } else {
            let token = Self::account_token(options).ok_or_else(|| {
                anyhow::anyhow!(
                    "seafile: account token is required (config.credentials.seafile_token)"
                )
            })?;
            headers.insert("Authorization".into(), format!("Token {token}"));
        }
        headers.insert("Accept".into(), "application/json".into());
        Ok(headers)
    }

    fn use_repo_token(options: &SourceOptions) -> bool {
        Self::repo_token(options).is_some()
    }

    async fn get_json(
        &self,
        options: &SourceOptions,
        url: &str,
        repo_scope: bool,
    ) -> Result<Value> {
        let headers = self.headers(options, repo_scope)?;
        let mut request = self.client.get(url);
        for (key, value) in headers {
            request = request.header(&key, value);
        }
        let response = request.send().await.context("seafile: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "seafile",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "seafile: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("seafile: invalid JSON response")
    }

    async fn get_text(
        &self,
        options: &SourceOptions,
        url: &str,
        repo_scope: bool,
    ) -> Result<String> {
        let headers = self.headers(options, repo_scope)?;
        let mut request = self.client.get(url);
        for (key, value) in headers {
            request = request.header(&key, value);
        }
        let response = request.send().await.context("seafile: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "seafile",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "seafile: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        Ok(String::from_utf8_lossy(&body).trim().to_string())
    }

    fn scope(options: &SourceOptions) -> String {
        options
            .extra
            .get("config.sync_scope")
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "account".into())
    }

    fn repo_id(options: &SourceOptions) -> String {
        options
            .extra
            .get("config.repo_id")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| options.target.trim().to_string())
    }

    fn sync_path(options: &SourceOptions) -> String {
        let raw = options
            .extra
            .get("config.sync_path")
            .map(|value| value.trim())
            .unwrap_or("/");
        Self::normalise_root(raw)
    }

    fn normalise_root(raw: &str) -> String {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/{trimmed}")
        }
    }

    async fn libraries(&self, options: &SourceOptions) -> Result<Vec<(String, String, String)>> {
        let scope = Self::scope(options);
        if scope == "account" {
            let url = format!("{}/api2/repos/", self.base(options)?);
            let value = self.get_json(options, &url, false).await?;
            let mut libraries = Vec::new();
            for repo in value.as_array().cloned().unwrap_or_default() {
                let id = repo.get("id").and_then(Value::as_str).unwrap_or_default();
                if id.is_empty() {
                    continue;
                }
                let name = repo.get("name").and_then(Value::as_str).unwrap_or(id);
                let root = if scope == "directory" {
                    Self::normalise_root(&Self::sync_path(options))
                } else {
                    "/".to_string()
                };
                libraries.push((id.to_string(), name.to_string(), root));
                if libraries.len() >= options.max_items.max(1) {
                    break;
                }
            }
            return Ok(libraries);
        }
        let repo_id = Self::repo_id(options);
        if repo_id.is_empty() {
            bail!("seafile: sync_scope={scope} requires repo_id");
        }
        let base = self.base(options)?;
        let name = if Self::use_repo_token(options) {
            let value = self
                .get_json(
                    options,
                    &format!("{base}/api/v2.1/via-repo-token/repo-info/"),
                    true,
                )
                .await
                .unwrap_or(Value::Null);
            value
                .get("repo_name")
                .or_else(|| value.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&repo_id)
                .to_string()
        } else {
            let value = self
                .get_json(options, &format!("{base}/api2/repos/{repo_id}/"), false)
                .await
                .unwrap_or(Value::Null);
            value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&repo_id)
                .to_string()
        };
        let root = if scope == "directory" {
            Self::normalise_root(&Self::sync_path(options))
        } else {
            "/".to_string()
        };
        Ok(vec![(repo_id, name, root)])
    }

    async fn directory(
        &self,
        options: &SourceOptions,
        repo_id: &str,
        path: &str,
    ) -> Result<Vec<Value>> {
        let base = self.base(options)?;
        let encoded: String = path
            .bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                    (byte as char).to_string()
                }
                _ => format!("%{byte:02X}"),
            })
            .collect();
        let value = if Self::use_repo_token(options) {
            self.get_json(
                options,
                &format!("{base}/api/v2.1/via-repo-token/dir/?path={encoded}"),
                true,
            )
            .await?
        } else {
            self.get_json(
                options,
                &format!("{base}/api2/repos/{repo_id}/dir/?p={encoded}"),
                false,
            )
            .await?
        };
        if let Some(entries) = value.get("dirent_list").and_then(Value::as_array) {
            return Ok(entries.clone());
        }
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    async fn walk(
        &self,
        options: &SourceOptions,
        repo_id: &str,
        path: &str,
        out: &mut Vec<(String, Value)>,
    ) -> Result<()> {
        if out.len() >= options.max_items.max(1) {
            return Ok(());
        }
        let entries = self.directory(options, repo_id, path).await?;
        for entry in entries {
            if out.len() >= options.max_items.max(1) {
                break;
            }
            let kind = entry
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let entry_path = format!("{}/{name}", path.trim_end_matches('/'));
            let entry_path = if entry_path.is_empty() {
                format!("/{name}")
            } else {
                entry_path
            };
            if kind == "dir" {
                Box::pin(self.walk(options, repo_id, &entry_path, out)).await?;
            } else if kind == "file" {
                out.push((entry_path, entry));
            }
        }
        Ok(())
    }

    async fn download(
        &self,
        options: &SourceOptions,
        repo_id: &str,
        path: &str,
    ) -> Result<Vec<u8>> {
        let base = self.base(options)?;
        let encoded: String = path
            .bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                    (byte as char).to_string()
                }
                _ => format!("%{byte:02X}"),
            })
            .collect();
        let link = if Self::use_repo_token(options) {
            let text = self
                .get_text(
                    options,
                    &format!("{base}/api/v2.1/via-repo-token/download-link/?path={encoded}"),
                    true,
                )
                .await?;
            text.trim_matches('"').to_string()
        } else {
            let text = self
                .get_text(
                    options,
                    &format!("{base}/api2/repos/{repo_id}/file/?p={encoded}&reuse=1"),
                    false,
                )
                .await?;
            text.trim_matches('"').to_string()
        };
        if link.is_empty() {
            bail!("seafile: empty download link for {path}");
        }
        let response = self
            .client
            .get(&link)
            .send()
            .await
            .context("seafile: download failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "seafile",
        )
        .await?;
        if !status.is_success() {
            bail!("seafile: download returned {}", status.as_u16());
        }
        Ok(body)
    }

    fn mtime(entry: &Value) -> String {
        let raw = entry.get("mtime").cloned().unwrap_or(Value::Null);
        let seconds = raw
            .as_i64()
            .or_else(|| raw.as_str().and_then(|text| text.parse::<i64>().ok()));
        if let Some(seconds) = seconds {
            return chrono::DateTime::from_timestamp(seconds, 0)
                .map(|time| time.to_rfc3339())
                .unwrap_or_default();
        }
        raw.as_str().unwrap_or_default().to_string()
    }

    /// Validate credentials and scope parameters.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let scope = Self::scope(options);
        if scope == "library" || scope == "directory" {
            if Self::repo_id(options).is_empty() {
                bail!("seafile: sync_scope={scope} requires repo_id");
            }
        }
        if scope == "directory" && Self::sync_path(options) == "/" {
            bail!("seafile: sync_scope=directory requires a non-root sync_path");
        }
        let base = self.base(options)?;
        if Self::use_repo_token(options) {
            let _ = self
                .get_json(
                    options,
                    &format!("{base}/api/v2.1/via-repo-token/repo-info/"),
                    true,
                )
                .await?;
            return Ok(());
        }
        let _ = Self::account_token(options).ok_or_else(|| {
            anyhow::anyhow!("seafile: account token is required (config.credentials.seafile_token)")
        })?;
        let _ = self
            .get_json(options, &format!("{base}/api2/account/info/"), false)
            .await?;
        if scope == "library" || scope == "directory" {
            let repo_id = Self::repo_id(options);
            let _ = self
                .get_json(options, &format!("{base}/api2/repos/{repo_id}/"), false)
                .await?;
        }
        Ok(())
    }

    /// List files as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let libraries = self.libraries(options).await?;
        let mut files = Vec::new();
        for (repo_id, repo_name, root) in libraries {
            let mut entries = Vec::new();
            Box::pin(self.walk(options, &repo_id, &root, &mut entries)).await?;
            for (path, entry) in entries {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let ext = std::path::Path::new(name)
                    .extension()
                    .map(|ext| format!(".{}", ext.to_string_lossy()))
                    .unwrap_or_default();
                let file_id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
                let mut metadata = HashMap::new();
                metadata.insert("repository".into(), repo_id.clone());
                metadata.insert("path".into(), path.clone());
                files.push(crate::connectors::RemoteFile {
                    id: format!("seafile:{repo_id}:{file_id}"),
                    name: name.to_string(),
                    path,
                    extension: ext,
                    size_bytes: entry
                        .get("size")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    updated_at: Self::mtime(&entry),
                    fingerprint: file_id.to_string(),
                    metadata,
                });
            }
            let _ = repo_name;
        }
        Ok(files)
    }

    /// Fetch files as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let libraries = self.libraries(options).await?;
        let mut docs = Vec::new();
        for (repo_id, repo_name, root) in libraries {
            let mut entries = Vec::new();
            Box::pin(self.walk(options, &repo_id, &root, &mut entries)).await?;
            for (path, entry) in entries {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let file_id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
                match self.download(options, &repo_id, &path).await {
                    Ok(bytes) => {
                        let ext = std::path::Path::new(name)
                            .extension()
                            .map(|ext| format!(".{}", ext.to_string_lossy()))
                            .unwrap_or_default();
                        let mut metadata = HashMap::new();
                        metadata.insert("repository".into(), repo_id.clone());
                        metadata.insert("path".into(), path.clone());
                        docs.push(ConnectorDoc {
                            id: format!("seafile:{repo_id}:{file_id}"),
                            blob: String::from_utf8_lossy(&bytes).to_string(),
                            source: DocumentSource::Seafile,
                            semantic_identifier: format!("{repo_name}{path}"),
                            extension: ext,
                            doc_updated_at: Self::mtime(&entry),
                            size_bytes: bytes.len(),
                            metadata,
                            raw_bytes: Some(bytes),
                        });
                    }
                    Err(error) => tracing::warn!("seafile: skip file {path}: {error:#}"),
                }
            }
        }
        Ok(docs)
    }
}


