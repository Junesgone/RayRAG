//! Salesforce CRM data source connector — mirrors RAGFlow
//! `salesforce_connector.py`.
//!
//! Acquires an OAuth client-credentials token from the instance, validates the
//! configured objects against `/sobjects`, then describes fields and runs SOQL
//! queries per object, mapping each record to a deterministic text document.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

pub const DEFAULT_OBJECTS: &[&str] = &[
    "Account",
    "Contact",
    "Opportunity",
    "Case",
    "Knowledge__kav",
];

/// Minimal Salesforce REST client.
pub struct SalesforceConnector {
    client: reqwest::Client,
}

impl Default for SalesforceConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl SalesforceConnector {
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

    fn instance_url(&self, options: &SourceOptions) -> Result<String> {
        let raw = {
            let primary = Self::get_opt(options, "config.credentials.instance_url");
            if primary.is_empty() {
                options.url.trim().to_string()
            } else {
                primary
            }
        };
        if raw.is_empty() {
            bail!("salesforce: instance_url is required (config.credentials.instance_url)");
        }
        Ok(raw.trim_end_matches('/').to_string())
    }

    fn api_version(options: &SourceOptions) -> String {
        let version = Self::get_opt(options, "config.api_version");
        if version.is_empty() {
            "v59.0".to_string()
        } else if version.starts_with('v') {
            version
        } else {
            format!("v{version}")
        }
    }

    fn objects(options: &SourceOptions) -> Vec<String> {
        let raw = Self::get_opt(options, "config.objects");
        if raw.is_empty() {
            return DEFAULT_OBJECTS.iter().map(|obj| obj.to_string()).collect();
        }
        raw.split(',')
            .map(str::trim)
            .filter(|obj| !obj.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn credentials(&self, options: &SourceOptions) -> Result<(String, String)> {
        let client_id = Self::get_opt(options, "config.credentials.client_id");
        let client_secret = Self::get_opt(options, "config.credentials.client_secret");
        if client_id.is_empty() || client_secret.is_empty() {
            bail!("salesforce: client_id and client_secret are required (config.credentials.*)");
        }
        Ok((client_id, client_secret))
    }

    async fn token(&self, options: &SourceOptions) -> Result<String> {
        let instance = self.instance_url(options)?;
        let (client_id, client_secret) = self.credentials(options)?;
        let response = self
            .client
            .post(format!("{instance}/services/oauth2/token"))
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", client_id.as_str()),
                ("client_secret", client_secret.as_str()),
            ])
            .send()
            .await
            .context("salesforce: token request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "salesforce",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "salesforce: token endpoint returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let value: Value =
            serde_json::from_slice(&body).context("salesforce: invalid token response")?;
        value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("salesforce: token response is missing access_token"))
    }

    async fn get_json(
        &self,
        options: &SourceOptions,
        token: &str,
        url: &str,
    ) -> Result<(u16, Value)> {
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .context("salesforce: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "salesforce",
        )
        .await?;
        if !status.is_success() {
            let snippet = String::from_utf8_lossy(&body)
                .chars()
                .take(200)
                .collect::<String>();
            bail!(
                "salesforce: upstream returned {}: {snippet}",
                status.as_u16()
            );
        }
        let value = serde_json::from_slice(&body).context("salesforce: invalid JSON response")?;
        Ok((status.as_u16(), value))
    }

    fn record_to_text(obj: &str, record: &Value) -> String {
        let mut lines = vec![format!("Salesforce {obj}")];
        if let Some(map) = record.as_object() {
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|key| key.as_str() != "attributes")
                .collect();
            keys.sort();
            for key in keys {
                let value = &map[key];
                if value.is_null() {
                    continue;
                }
                if value.as_str() == Some("") {
                    continue;
                }
                let text = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                lines.push(format!("{key}: {text}"));
            }
        }
        lines.join("\n")
    }

    async fn fields(
        &self,
        options: &SourceOptions,
        token: &str,
        base: &str,
        obj: &str,
    ) -> Result<Option<Vec<String>>> {
        let url = format!("{base}/sobjects/{obj}/describe");
        let response = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .context("salesforce: describe request failed")?;
        let status = response.status().as_u16();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "salesforce",
        )
        .await?;
        if status == 404 || status == 400 {
            let snippet = String::from_utf8_lossy(&body).to_ascii_uppercase();
            if obj == "Knowledge__kav"
                && (snippet.contains("NOT_FOUND") || snippet.contains("INVALID_TYPE"))
            {
                return Ok(None);
            }
            bail!(
                "salesforce: describe {obj} returned {status}: {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        if status < 200 || status >= 300 {
            bail!("salesforce: describe {obj} returned {status}");
        }
        let value: Value =
            serde_json::from_slice(&body).context("salesforce: invalid describe response")?;
        let mut fields = Vec::new();
        for field in value
            .get("fields")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let kind = field
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if kind == "address" || kind == "location" {
                continue;
            }
            if let Some(name) = field.get("name").and_then(Value::as_str) {
                fields.push(name.to_string());
            }
        }
        if !fields.iter().any(|field| field == "Id") {
            fields.insert(0, "Id".into());
        }
        Ok(Some(fields))
    }

    async fn collect(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let instance = self.instance_url(options)?;
        let token = self.token(options).await?;
        let base = format!("{instance}/services/data/{}", Self::api_version(options));
        let mut docs = Vec::new();
        for obj in Self::objects(options) {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            let fields = match self.fields(options, &token, &base, &obj).await? {
                Some(fields) => fields,
                None => continue,
            };
            let soql = format!(
                "SELECT {} FROM {obj} ORDER BY SystemModstamp ASC",
                fields.join(",")
            );
            let mut url = format!("{base}/query");
            let mut query_params = vec![("q", soql.clone())];
            let mut next_url: Option<String> = None;
            let mut guard = 0usize;
            loop {
                guard += 1;
                if guard > 100 {
                    break;
                }
                let request = if let Some(next) = &next_url {
                    self.client
                        .get(next)
                        .header("Authorization", format!("Bearer {token}"))
                        .header("Accept", "application/json")
                } else {
                    self.client
                        .get(&url)
                        .query(&query_params)
                        .header("Authorization", format!("Bearer {token}"))
                        .header("Accept", "application/json")
                };
                let response = request.send().await.context("salesforce: query failed")?;
                let status = response.status();
                let body = crate::common::cmd_timeout::read_body_limited(
                    response,
                    crate::common::cmd_timeout::connector_body_limit_bytes(),
                    "salesforce",
                )
                .await?;
                if !status.is_success() {
                    bail!(
                        "salesforce: query {obj} returned {}: {}",
                        status.as_u16(),
                        String::from_utf8_lossy(&body)
                            .chars()
                            .take(200)
                            .collect::<String>()
                    );
                }
                let page: Value =
                    serde_json::from_slice(&body).context("salesforce: invalid query response")?;
                for record in page
                    .get("records")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    if docs.len() >= options.max_items.max(1) {
                        break;
                    }
                    let id = record.get("Id").and_then(Value::as_str).unwrap_or_default();
                    if id.is_empty() {
                        continue;
                    }
                    let name = record
                        .get("Name")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .or_else(|| {
                            record
                                .get("Subject")
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty())
                        })
                        .or_else(|| {
                            record
                                .get("Title")
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty())
                        })
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{obj}/{id}"));
                    let modified = record
                        .get("SystemModstamp")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let blob = Self::record_to_text(&obj, &record);
                    let mut metadata = HashMap::new();
                    metadata.insert("object".into(), obj.clone());
                    metadata.insert("record_id".into(), id.to_string());
                    metadata.insert("web_url".into(), format!("{instance}/{id}"));
                    docs.push(ConnectorDoc {
                        id: format!("{obj}/{id}"),
                        size_bytes: blob.len(),
                        blob,
                        source: DocumentSource::Salesforce,
                        semantic_identifier: name,
                        extension: ".txt".into(),
                        doc_updated_at: modified,
                        metadata,
                        raw_bytes: None,
                    });
                }
                next_url = page
                    .get("nextRecordsUrl")
                    .and_then(Value::as_str)
                    .map(|next| format!("{instance}{next}"));
                if next_url.is_none() || docs.len() >= options.max_items.max(1) {
                    break;
                }
                let _ = &mut url;
                let _ = &mut query_params;
            }
        }
        Ok(docs)
    }

    /// Validate the token and configured objects via `/sobjects`.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let instance = self.instance_url(options)?;
        let token = self.token(options).await?;
        let base = format!("{instance}/services/data/{}", Self::api_version(options));
        let (_, value) = self
            .get_json(options, &token, &format!("{base}/sobjects"))
            .await?;
        let sobjects = value
            .get("sobjects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if sobjects.is_empty() {
            bail!("salesforce: /sobjects response is missing sobjects");
        }
        let mut queryable = HashMap::new();
        for object in sobjects {
            if let Some(name) = object.get("name").and_then(Value::as_str) {
                queryable.insert(
                    name.to_string(),
                    object
                        .get("queryable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                );
            }
        }
        let mut unknown = Vec::new();
        let mut non_queryable = Vec::new();
        for obj in Self::objects(options) {
            match queryable.get(&obj) {
                Some(true) => {}
                Some(false) => non_queryable.push(obj),
                None => {
                    if obj != "Knowledge__kav" {
                        unknown.push(obj);
                    }
                }
            }
        }
        if !unknown.is_empty() || !non_queryable.is_empty() {
            let mut problems = Vec::new();
            if !unknown.is_empty() {
                problems.push(format!("unknown object(s): {}", unknown.join(", ")));
            }
            if !non_queryable.is_empty() {
                problems.push(format!(
                    "non-queryable object(s): {}",
                    non_queryable.join(", ")
                ));
            }
            bail!(
                "salesforce: 'objects' configuration is invalid — {}. Check for typos and that the execution user has read access to each object.",
                problems.join("; ")
            );
        }
        Ok(())
    }

    /// List Salesforce records as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.collect(options).await? {
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "Salesforce".into());
            let object = metadata.get("object").cloned().unwrap_or_default();
            files.push(crate::connectors::RemoteFile {
                id: doc.id,
                name: doc.semantic_identifier,
                path: object,
                extension: doc.extension,
                size_bytes: doc.size_bytes as u64,
                updated_at: doc.doc_updated_at.clone(),
                fingerprint: doc.doc_updated_at,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch Salesforce records as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.collect(options).await
    }
}


