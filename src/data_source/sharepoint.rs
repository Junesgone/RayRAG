//! SharePoint Online data source connector — mirrors RAGFlow
//! `sharepoint_connector.py` for site document libraries.
//!
//! Acquires a Microsoft Graph application token, resolves the configured site
//! URL, walks every document library with delta queries and downloads supported
//! Office/PDF/text files.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

const SUPPORTED_EXTENSIONS: &[&str] = &[
    ".pdf", ".docx", ".doc", ".xlsx", ".xls", ".pptx", ".ppt", ".txt", ".md", ".csv",
];

/// Minimal Microsoft Graph SharePoint client.
pub struct SharePointConnector {
    client: reqwest::Client,
}

impl Default for SharePointConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) => format!(".{}", ext.to_ascii_lowercase()),
        None => String::new(),
    }
}

impl SharePointConnector {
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
        let tenant = get("config.credentials.tenant_id");
        let client_id = get("config.credentials.client_id");
        let secret = get("config.credentials.client_secret");
        match (tenant, client_id, secret) {
            (Some(tenant), Some(client_id), Some(secret)) => Ok((tenant, client_id, secret)),
            _ => bail!(
                "sharepoint: tenant_id, client_id and client_secret are required (config.credentials.*)"
            ),
        }
    }

    fn site_url(&self, options: &SourceOptions) -> Result<String> {
        let raw = options
            .extra
            .get("config.credentials.site_url")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("sharepoint: site_url is required (config.credentials.site_url)")
            })?;
        Ok(raw)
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
            .context("sharepoint: token request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "sharepoint",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "sharepoint: token endpoint returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let value: Value =
            serde_json::from_slice(&body).context("sharepoint: invalid token response")?;
        value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("sharepoint: token response is missing access_token"))
    }

    async fn get_json(&self, token: &str, url: &str) -> Result<Value> {
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .context("sharepoint: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "sharepoint",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "sharepoint: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("sharepoint: invalid JSON response")
    }

    fn site_key(&self, options: &SourceOptions) -> Result<String> {
        let raw = self.site_url(options)?;
        let without_scheme = raw
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(&raw)
            .trim_end_matches('/');
        let (host, path) = match without_scheme.split_once('/') {
            Some((host, path)) => (host, format!("/{}", path.trim_matches('/'))),
            None => (without_scheme, String::new()),
        };
        if host.is_empty() {
            bail!("sharepoint: site_url is missing a host name");
        }
        if path.is_empty() {
            Ok(host.to_string())
        } else {
            Ok(format!("{host}:{path}"))
        }
    }

    async fn site_id(&self, token: &str, options: &SourceOptions) -> Result<String> {
        let key = self.site_key(options)?;
        let base = self.graph_base(options);
        let value = self
            .get_json(
                token,
                &format!("{base}/sites/{key}?$select=id,displayName,webUrl"),
            )
            .await?;
        value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("sharepoint: site response is missing id"))
    }

    async fn drives(
        &self,
        token: &str,
        options: &SourceOptions,
        site_id: &str,
    ) -> Result<Vec<String>> {
        let base = self.graph_base(options);
        let mut url = format!("{base}/sites/{site_id}/drives");
        let mut drives = Vec::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let value = self.get_json(token, &url).await?;
            for drive in value
                .get("value")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if let Some(id) = drive.get("id").and_then(Value::as_str) {
                    drives.push(id.to_string());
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
        Ok(drives)
    }

    async fn items(
        &self,
        token: &str,
        options: &SourceOptions,
        drive_id: &str,
    ) -> Result<Vec<(String, Value)>> {
        let base = self.graph_base(options);
        let mut url = format!("{base}/drives/{drive_id}/root/delta");
        let mut rows = Vec::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let value = self.get_json(token, &url).await?;
            for item in value
                .get("value")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if item.get("deleted").is_some() || item.get("file").is_none() {
                    continue;
                }
                let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                if !SUPPORTED_EXTENSIONS.contains(&extension(name).as_str()) {
                    continue;
                }
                rows.push((drive_id.to_string(), item));
                if rows.len() >= options.max_items.max(1) {
                    return Ok(rows);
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
        Ok(rows)
    }

    async fn download(
        &self,
        token: &str,
        options: &SourceOptions,
        drive_id: &str,
        item_id: &str,
    ) -> Result<Vec<u8>> {
        let base = self.graph_base(options);
        let url = format!("{base}/drives/{drive_id}/items/{item_id}/content");
        let response = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .context("sharepoint: download failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "sharepoint",
        )
        .await?;
        if !status.is_success() {
            bail!("sharepoint: download returned {}", status.as_u16());
        }
        Ok(body)
    }

    /// Validate credentials and resolve the target site.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let token = self.token(options).await?;
        let _ = self.site_id(&token, options).await?;
        Ok(())
    }

    /// List supported files as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let token = self.token(options).await?;
        let site_id = self.site_id(&token, options).await?;
        let mut files = Vec::new();
        for drive_id in self.drives(&token, options, &site_id).await? {
            for (drive_id, item) in self.items(&token, options, &drive_id).await? {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                let updated = item
                    .get("lastModifiedDateTime")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut metadata = HashMap::new();
                metadata.insert("site_id".into(), site_id.clone());
                metadata.insert("drive_id".into(), drive_id);
                metadata.insert(
                    "web_url".into(),
                    item.get("webUrl")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                );
                files.push(crate::connectors::RemoteFile {
                    id: id.to_string(),
                    name: name.to_string(),
                    path: item
                        .get("parentReference")
                        .and_then(|parent| parent.get("path"))
                        .and_then(Value::as_str)
                        .map(|path| format!("{path}/{name}"))
                        .unwrap_or_else(|| name.to_string()),
                    extension: extension(name),
                    size_bytes: item.get("size").and_then(Value::as_u64).unwrap_or_default(),
                    updated_at: updated.clone(),
                    fingerprint: updated,
                    metadata,
                });
            }
        }
        Ok(files)
    }

    /// Fetch supported files as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let token = self.token(options).await?;
        let site_id = self.site_id(&token, options).await?;
        let mut docs = Vec::new();
        for drive_id in self.drives(&token, options, &site_id).await? {
            for (drive_id, item) in self.items(&token, options, &drive_id).await? {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                if id.is_empty() || name.is_empty() {
                    continue;
                }
                match self.download(&token, options, &drive_id, id).await {
                    Ok(bytes) => {
                        let mut metadata = HashMap::new();
                        metadata.insert("site_id".into(), site_id.clone());
                        metadata.insert("drive_id".into(), drive_id.clone());
                        metadata.insert(
                            "web_url".into(),
                            item.get("webUrl")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        );
                        metadata.insert(
                            "created_by".into(),
                            item.pointer("/createdBy/user/displayName")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        );
                        docs.push(ConnectorDoc {
                            id: format!("sharepoint:{site_id}:{id}"),
                            blob: String::from_utf8_lossy(&bytes).to_string(),
                            size_bytes: bytes.len(),
                            source: DocumentSource::SharePoint,
                            semantic_identifier: name.to_string(),
                            extension: extension(name),
                            doc_updated_at: item
                                .get("lastModifiedDateTime")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            metadata,
                            raw_bytes: Some(bytes),
                        });
                    }
                    Err(error) => tracing::warn!("sharepoint: skip {name}: {error:#}"),
                }
            }
        }
        Ok(docs)
    }
}


