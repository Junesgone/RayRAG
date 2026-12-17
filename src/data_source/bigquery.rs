//! Google BigQuery data source connector — mirrors RAGFlow
//! `bigquery_connector.py`.
//!
//! Authenticates with a service-account JSON key (RS256 JWT exchanged for an
//! OAuth access token), runs a table or custom SQL query against the BigQuery
//! REST API and maps rows to text documents.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{SignatureEncoding, Signer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal BigQuery REST client.
pub struct BigQueryConnector {
    client: reqwest::Client,
}

impl Default for BigQueryConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl BigQueryConnector {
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

    fn project_id(options: &SourceOptions) -> Result<String> {
        let project = Self::get_opt(options, "config.project_id");
        if project.is_empty() {
            bail!("bigquery: project_id is required (config.project_id)");
        }
        Ok(project)
    }

    fn api_base(&self, options: &SourceOptions) -> String {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty() {
            "https://bigquery.googleapis.com/bigquery/v2".to_string()
        } else if raw.ends_with("/bigquery/v2") {
            raw.to_string()
        } else {
            format!("{raw}/bigquery/v2")
        }
    }

    fn service_account(options: &SourceOptions) -> Result<Value> {
        let raw = {
            let primary = Self::get_opt(options, "config.credentials.service_account_json");
            if primary.is_empty() {
                options.token.trim().to_string()
            } else {
                primary
            }
        };
        if raw.is_empty() {
            bail!(
                "bigquery: service account JSON is required (config.credentials.service_account_json)"
            );
        }
        serde_json::from_str(&raw).context("bigquery: invalid service_account_json")
    }

    fn build_jwt(service: &Value) -> Result<String> {
        let email = service
            .get("client_email")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("bigquery: service account JSON is missing client_email")
            })?;
        let key_pem = service
            .get("private_key")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("bigquery: service account JSON is missing private_key")
            })?;
        let token_uri = service
            .get("token_uri")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("https://oauth2.googleapis.com/token");
        let private_key = rsa::RsaPrivateKey::from_pkcs8_pem(key_pem)
            .or_else(|_| rsa::RsaPrivateKey::from_pkcs1_pem(key_pem))
            .context("bigquery: unable to parse service account private_key")?;
        let now = chrono::Utc::now().timestamp();
        let header = json!({"alg": "RS256", "typ": "JWT"});
        let claims = json!({
            "iss": email,
            "scope": "https://www.googleapis.com/auth/bigquery.readonly",
            "aud": token_uri,
            "iat": now,
            "exp": now + 3600,
        });
        let encode = |value: &Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string().as_bytes())
        };
        let signing_input = format!("{}.{}", encode(&header), encode(&claims));
        let signing_key = SigningKey::<Sha256>::new(private_key);
        let signature = signing_key.sign(signing_input.as_bytes());
        let signature =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.to_bytes());
        Ok(format!("{signing_input}.{signature}"))
    }

    async fn token(&self, options: &SourceOptions) -> Result<String> {
        let service = Self::service_account(options)?;
        let token_uri = service
            .get("token_uri")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("https://oauth2.googleapis.com/token")
            .to_string();
        let assertion = Self::build_jwt(&service)?;
        let response = self
            .client
            .post(&token_uri)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .context("bigquery: token request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "bigquery",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "bigquery: token endpoint returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let value: Value =
            serde_json::from_slice(&body).context("bigquery: invalid token response")?;
        value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("bigquery: token response is missing access_token"))
    }

    fn columns(options: &SourceOptions, key: &str) -> Vec<String> {
        Self::get_opt(options, key)
            .split(',')
            .map(str::trim)
            .filter(|col| !col.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn table_mode(options: &SourceOptions) -> bool {
        Self::get_opt(options, "config.query").is_empty()
    }

    fn base_query(options: &SourceOptions) -> Result<String> {
        let custom = Self::get_opt(options, "config.query");
        if !custom.is_empty() {
            return Ok(custom.trim_end_matches(';').to_string());
        }
        let project = Self::project_id(options)?;
        let dataset = Self::get_opt(options, "config.dataset_id");
        let table = Self::get_opt(options, "config.table_id");
        if dataset.is_empty() || table.is_empty() {
            bail!("bigquery: either a custom query or both dataset_id and table_id are required");
        }
        Ok(format!("SELECT * FROM `{project}.{dataset}.{table}`"))
    }

    fn rows_from_response(value: &Value) -> Vec<HashMap<String, Value>> {
        let schema = value
            .pointer("/schema/fields")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let names: Vec<String> = schema
            .iter()
            .filter_map(|field| {
                field
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        let mut rows = Vec::new();
        for row in value
            .get("rows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let cells = row
                .get("f")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut map = HashMap::new();
            for (index, name) in names.iter().enumerate() {
                if let Some(cell) = cells.get(index) {
                    let cell_value = cell.get("v").cloned().unwrap_or(Value::Null);
                    map.insert(name.clone(), cell_value);
                }
            }
            rows.push(map);
        }
        rows
    }

    fn render_value(value: &Value) -> String {
        match value {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        }
    }

    fn row_doc(
        options: &SourceOptions,
        project: &str,
        row: &HashMap<String, Value>,
    ) -> ConnectorDoc {
        let content_columns = Self::columns(options, "config.content_columns");
        let metadata_columns = Self::columns(options, "config.metadata_columns");
        let id_column = Self::get_opt(options, "config.id_column");
        let timestamp_column = Self::get_opt(options, "config.timestamp_column");
        let mut parts = Vec::new();
        for column in &content_columns {
            if let Some(value) = row.get(column)
                && !value.is_null()
            {
                parts.push(format!("【{column}】:\n{}", Self::render_value(value)));
            }
        }
        let content = parts.join("\n\n");
        let dataset = Self::get_opt(options, "config.dataset_id");
        let table = Self::get_opt(options, "config.table_id");
        let prefix = if Self::table_mode(options) && !dataset.is_empty() && !table.is_empty() {
            format!("bigquery:{project}:{dataset}.{table}")
        } else {
            format!("bigquery:{project}:query")
        };
        let id = if !id_column.is_empty() {
            match row.get(&id_column).filter(|value| !value.is_null()) {
                Some(value) => format!("{prefix}:{}", Self::render_value(value)),
                None => {
                    let digest = hex::encode(Sha256::digest(content.as_bytes()));
                    format!("{prefix}:{}", &digest[..32])
                }
            }
        } else {
            let digest = hex::encode(Sha256::digest(content.as_bytes()));
            format!("{prefix}:{}", &digest[..32])
        };
        let semantic_source = content_columns
            .first()
            .and_then(|column| row.get(column))
            .map(Self::render_value)
            .unwrap_or_default();
        let semantic_identifier = {
            let cleaned = semantic_source.replace(['\n', '\r'], " ");
            let trimmed = cleaned.trim();
            if trimmed.is_empty() {
                "bigquery_record".to_string()
            } else {
                trimmed.chars().take(100).collect()
            }
        };
        let mut metadata = HashMap::new();
        for column in &metadata_columns {
            if let Some(value) = row.get(column).filter(|value| !value.is_null()) {
                metadata.insert(column.clone(), Self::render_value(value));
            }
        }
        let updated = if timestamp_column.is_empty() {
            String::new()
        } else {
            row.get(&timestamp_column)
                .filter(|value| !value.is_null())
                .map(Self::render_value)
                .unwrap_or_default()
        };
        ConnectorDoc {
            id,
            size_bytes: content.len(),
            blob: content,
            source: DocumentSource::BigQuery,
            semantic_identifier,
            extension: ".txt".into(),
            doc_updated_at: updated,
            metadata,
            raw_bytes: None,
        }
    }

    async fn fetch_json(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let response = request
            .header("Accept", "application/json")
            .send()
            .await
            .context("bigquery: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "bigquery",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "bigquery: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("bigquery: invalid JSON response")
    }

    async fn collect(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let project = Self::project_id(options)?;
        let token = self.token(options).await?;
        let base = self.api_base(options);
        let query = Self::base_query(options)?;
        let page_size = Self::get_opt(options, "config.page_size")
            .parse::<u64>()
            .unwrap_or(1000);
        let mut body = json!({
            "query": query,
            "useLegacySql": false,
            "maxResults": page_size,
        });
        if let Some(object) = body.as_object_mut() {
            let location = Self::get_opt(options, "config.location");
            if !location.is_empty() {
                object.insert("location".into(), json!(location));
            }
            let cache = Self::get_opt(options, "config.use_query_cache");
            if !cache.is_empty() {
                object.insert("useQueryCache".into(), json!(cache != "false"));
            }
            let billed = Self::get_opt(options, "config.maximum_bytes_billed");
            if !billed.is_empty() {
                object.insert("maximumBytesBilled".into(), json!(billed));
            }
            let timeout_ms = Self::get_opt(options, "config.job_timeout_ms");
            if !timeout_ms.is_empty() {
                if let Ok(value) = timeout_ms.parse::<u64>() {
                    object.insert("timeoutMs".into(), json!(value));
                }
            }
        }
        let first = self
            .fetch_json(
                self.client
                    .post(format!("{base}/projects/{project}/queries"))
                    .header("Authorization", format!("Bearer {token}"))
                    .json(&body),
            )
            .await?;
        let job_id = first
            .pointer("/jobReference/jobId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut rows = Self::rows_from_response(&first);
        let mut page_token = first
            .get("pageToken")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let location = Self::get_opt(options, "config.location");
        let mut guard = 0usize;
        while !page_token.is_empty() && guard < 100 && rows.len() < options.max_items.max(1) {
            guard += 1;
            if job_id.is_empty() {
                break;
            }
            let page_size_text = page_size.to_string();
            let mut query = vec![
                ("pageToken", page_token.as_str()),
                ("maxResults", page_size_text.as_str()),
            ];
            if !location.is_empty() {
                query.push(("location", location.as_str()));
            }
            let response = self
                .fetch_json(
                    self.client
                        .get(format!("{base}/projects/{project}/queries/{job_id}"))
                        .query(&query)
                        .header("Authorization", format!("Bearer {token}")),
                )
                .await?;
            rows.extend(Self::rows_from_response(&response));
            page_token = response
                .get("pageToken")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        let mut docs = Vec::new();
        for row in &rows {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            docs.push(Self::row_doc(options, &project, row));
        }
        Ok(docs)
    }

    /// Validate credentials and query execution with one row.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let mut probe = (*options).clone();
        probe.max_items = 1;
        let _ = self.collect(&probe).await?;
        Ok(())
    }

    /// List rows as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.collect(options).await? {
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "BigQuery".into());
            files.push(crate::connectors::RemoteFile {
                id: doc.id,
                name: doc.semantic_identifier,
                path: String::new(),
                extension: doc.extension,
                size_bytes: doc.size_bytes as u64,
                updated_at: doc.doc_updated_at.clone(),
                fingerprint: doc.doc_updated_at,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch rows as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.collect(options).await
    }
}


