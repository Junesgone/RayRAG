//! Generic REST API data source connector — mirrors RAGFlow
//! `rest_api_connector.py`.
//!
//! Configurable URL/method/headers/query params, auth (none, API key header,
//! bearer, basic), item extraction (`items_path`), field mapping
//! (`id_field`, `content_fields`, `metadata_fields`) and page/offset/cursor
//! pagination.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal generic REST client.
pub struct RestApiConnector {
    client: reqwest::Client,
}

impl Default for RestApiConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn html_to_text(input: &str) -> String {
    if !input.contains('<') || !input.contains('>') {
        return input.trim().to_string();
    }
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

fn text_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn parse_text_map(value: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return map;
    }
    if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(trimmed) {
        for (key, value) in object {
            map.insert(key, text_value(&value));
        }
        return map;
    }
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    map
}

fn string_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
        return items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => text_value(other),
            })
            .filter(|item| !item.trim().is_empty())
            .collect();
    }
    trimmed
        .split(|ch| ch == ',' || ch == '\n')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

impl RestApiConnector {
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

    fn url(&self, options: &SourceOptions) -> Result<String> {
        let raw = {
            let primary = Self::get_opt(options, "config.url");
            if primary.is_empty() {
                options.url.trim().to_string()
            } else {
                primary
            }
        };
        if raw.is_empty() {
            bail!("rest_api: URL is required (config.url)");
        }
        Ok(raw)
    }

    fn method(options: &SourceOptions) -> String {
        let method = Self::get_opt(options, "config.method");
        if method.is_empty() {
            "GET".into()
        } else {
            method.to_ascii_uppercase()
        }
    }

    fn prefixed_map(options: &SourceOptions, prefix: &str) -> HashMap<String, String> {
        let mut map = HashMap::new();
        let direct = Self::get_opt(options, prefix);
        if !direct.is_empty() {
            map.extend(parse_text_map(&direct));
        }
        let path = format!("{prefix}.");
        for (key, value) in &options.extra {
            if let Some(suffix) = key.strip_prefix(&path) {
                map.insert(suffix.to_string(), value.clone());
            }
        }
        map
    }

    fn auth_headers(options: &SourceOptions) -> Result<HashMap<String, String>> {
        let auth_type = Self::get_opt(options, "config.auth_type");
        let mut headers = HashMap::new();
        match auth_type.as_str() {
            "" | "none" => {}
            "api_key_header" => {
                let header = Self::get_opt(options, "config.auth_config.header_name");
                let key = {
                    let primary = Self::get_opt(options, "config.credentials.api_key");
                    if primary.is_empty() {
                        let value = Self::get_opt(options, "config.auth_config.api_key_value");
                        if value.is_empty() {
                            Self::get_opt(options, "config.auth_config.api_key")
                        } else {
                            value
                        }
                    } else {
                        primary
                    }
                };
                if header.is_empty() || key.is_empty() {
                    bail!(
                        "rest_api (api_key_header) requires auth_config.header_name and credentials.api_key"
                    );
                }
                headers.insert(header, key);
            }
            "bearer" => {
                let token = Self::get_opt(options, "config.credentials.token");
                if token.is_empty() {
                    bail!("rest_api (bearer) requires credentials.token");
                }
                headers.insert("Authorization".into(), format!("Bearer {token}"));
            }
            "basic" => {
                let username = Self::get_opt(options, "config.credentials.username");
                let password = Self::get_opt(options, "config.credentials.password");
                if username.is_empty() || password.is_empty() {
                    bail!(
                        "rest_api (basic) requires credentials.username and credentials.password"
                    );
                }
                headers.insert(
                    "Authorization".into(),
                    format!(
                        "Basic {}",
                        base64::engine::general_purpose::STANDARD
                            .encode(format!("{username}:{password}").as_bytes())
                    ),
                );
            }
            other => bail!("rest_api: unsupported auth_type '{other}'"),
        }
        Ok(headers)
    }

    fn get_field(item: &Value, path: &str) -> Option<Value> {
        if path.is_empty() {
            return None;
        }
        let mut current = item.clone();
        for segment in path.split('.') {
            let (name, index) = match segment.split_once('[') {
                Some((name, rest)) => {
                    let idx = rest.trim_end_matches(']');
                    (name, Some(idx.to_string()))
                }
                None => (segment, None),
            };
            if !name.is_empty() {
                current = current.get(name)?.clone();
            }
            if let Some(index) = index {
                if index == "*" {
                    return Some(current);
                }
                let position: usize = index.parse().ok()?;
                current = current.get(position)?.clone();
            }
        }
        Some(current)
    }

    fn extract_items(value: &Value, items_path: &str) -> Vec<Value> {
        if !items_path.is_empty() {
            let path = items_path.trim_start_matches("$.");
            if let Some(found) = Self::get_field(value, path) {
                return match found {
                    Value::Array(items) => items,
                    Value::Null => Vec::new(),
                    other => vec![other],
                };
            }
            return Vec::new();
        }
        match value {
            Value::Array(items) => items.clone(),
            Value::Object(map) => {
                for key in ["items", "results", "data", "records"] {
                    if let Some(Value::Array(items)) = map.get(key) {
                        return items.clone();
                    }
                }
                for item in map.values() {
                    if let Value::Array(items) = item {
                        return items.clone();
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn pagination_config(options: &SourceOptions, key: &str) -> String {
        let value = Self::get_opt(options, &format!("config.pagination_config.{key}"));
        if value.is_empty() {
            Self::get_opt(options, &format!("config.pagination_config.{key}"))
        } else {
            value
        }
    }

    fn request_body(options: &SourceOptions) -> Option<Value> {
        let direct = Self::get_opt(options, "config.request_body");
        if !direct.is_empty() {
            if let Ok(value) = serde_json::from_str::<Value>(&direct) {
                return Some(value);
            }
        }
        let prefix = "config.request_body.";
        let mut map = serde_json::Map::new();
        for (key, value) in &options.extra {
            if key.starts_with(prefix) {
                let field = key.trim_start_matches(prefix).replace('.', "/");
                let parsed: Value =
                    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.clone()));
                map.insert(field, parsed);
            }
        }
        if map.is_empty() {
            None
        } else {
            Some(Value::Object(map))
        }
    }

    async fn fetch_page(
        &self,
        options: &SourceOptions,
        extra_params: &HashMap<String, String>,
    ) -> Result<Value> {
        let url = self.url(options)?;
        let method = Self::method(options);
        let mut query = Self::prefixed_map(options, "config.query_params");
        query.extend(extra_params.clone());
        let mut headers = Self::prefixed_map(options, "config.headers");
        headers.extend(Self::auth_headers(options)?);
        let mut request = match method.as_str() {
            "POST" => self.client.post(&url),
            "PUT" => self.client.put(&url),
            "PATCH" => self.client.patch(&url),
            "DELETE" => self.client.delete(&url),
            _ => self.client.get(&url),
        };
        for (key, value) in &headers {
            request = request.header(key, value);
        }
        if !query.is_empty() {
            request = request.query(&query);
        }
        if let Some(body) = Self::request_body(options) {
            if method != "GET" && method != "DELETE" {
                request = request.json(&body);
            }
        }
        let response = request
            .header("Accept", "application/json")
            .send()
            .await
            .context("rest_api: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "rest_api",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "rest_api: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        Ok(serde_json::from_slice(&body).context("rest_api: invalid JSON response")?)
    }

    fn item_doc(
        &self,
        options: &SourceOptions,
        item: &Value,
        index: usize,
    ) -> Option<ConnectorDoc> {
        let content_fields = string_list(&Self::get_opt(options, "config.content_fields"));
        if content_fields.is_empty() {
            return None;
        }
        let metadata_fields = string_list(&Self::get_opt(options, "config.metadata_fields"));
        let id_field = Self::get_opt(options, "config.id_field");
        let raw_id = if id_field.is_empty() {
            None
        } else {
            Self::get_field(item, &id_field).map(|value| text_value(&value))
        };
        let seed = raw_id
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("{index}:{}", item));
        let digest = hex::encode(Sha256::digest(seed.as_bytes()));
        let id = format!("rest_api:{}", &digest[..32]);
        let mut parts = Vec::new();
        for field in &content_fields {
            if let Some(value) = Self::get_field(item, field) {
                let text = html_to_text(&text_value(&value));
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        }
        let content = parts.join("\n");
        let mut metadata = HashMap::new();
        for field in &metadata_fields {
            if let Some(value) = Self::get_field(item, field) {
                metadata.insert(field.clone(), text_value(&value));
            }
        }
        if let Some(raw_id) = raw_id.filter(|value| !value.is_empty()) {
            metadata.insert("record_id".into(), raw_id);
        }
        let semantic_source = content_fields
            .first()
            .and_then(|field| Self::get_field(item, field))
            .map(|value| html_to_text(&text_value(&value)))
            .unwrap_or_default();
        let semantic_identifier: String = {
            let cleaned = semantic_source.replace(['\n', '\r'], " ");
            let trimmed = cleaned.trim();
            if trimmed.is_empty() {
                id.clone()
            } else {
                trimmed.chars().take(100).collect()
            }
        };
        let updated = {
            let field = Self::get_opt(options, "config.poll_timestamp_field");
            if field.is_empty() {
                String::new()
            } else {
                Self::get_field(item, &field)
                    .map(|value| text_value(&value))
                    .unwrap_or_default()
            }
        };
        Some(ConnectorDoc {
            id,
            size_bytes: content.len(),
            blob: content,
            source: DocumentSource::RestApi,
            semantic_identifier,
            extension: ".txt".into(),
            doc_updated_at: updated,
            metadata,
            raw_bytes: None,
        })
    }

    async fn collect(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let _ = self.url(options)?;
        let _ = Self::auth_headers(options)?;
        let content_fields = string_list(&Self::get_opt(options, "config.content_fields"));
        if content_fields.is_empty() {
            bail!("rest_api: at least one content field must be configured (content_fields)");
        }
        let pagination = Self::get_opt(options, "config.pagination_type");
        let items_path = Self::get_opt(options, "config.items_path");
        let max_pages = Self::get_opt(options, "config.max_pages")
            .parse::<usize>()
            .unwrap_or(100)
            .max(1);
        let page_size = Self::pagination_config(options, "page_size")
            .parse::<usize>()
            .unwrap_or(0);
        let per_page = if page_size > 0 {
            page_size
        } else {
            options.max_items.max(1)
        };
        let mut page = Self::pagination_config(options, "start_page")
            .parse::<usize>()
            .unwrap_or(1);
        let mut offset = Self::pagination_config(options, "start_offset")
            .parse::<usize>()
            .unwrap_or(0);
        let mut cursor = Self::pagination_config(options, "initial_cursor");
        let mut seen_cursors: Vec<String> = vec![cursor.clone()];
        let mut docs = Vec::new();
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > max_pages {
                break;
            }
            let mut params: HashMap<String, String> = HashMap::new();
            match pagination.as_str() {
                "page" => {
                    let page_param = {
                        let value = Self::pagination_config(options, "page_param");
                        if value.is_empty() {
                            "page".to_string()
                        } else {
                            value
                        }
                    };
                    params.insert(page_param, page.to_string());
                    let size_param = Self::pagination_config(options, "page_size_param");
                    if !size_param.is_empty() {
                        params.insert(size_param, per_page.to_string());
                    }
                }
                "offset" => {
                    let offset_param = {
                        let value = Self::pagination_config(options, "offset_param");
                        if value.is_empty() {
                            "offset".to_string()
                        } else {
                            value
                        }
                    };
                    params.insert(offset_param, offset.to_string());
                    let limit_param = Self::pagination_config(options, "limit_param");
                    if !limit_param.is_empty() {
                        params.insert(limit_param, per_page.to_string());
                    }
                }
                "cursor" => {
                    if !cursor.is_empty() {
                        let cursor_param = {
                            let value = Self::pagination_config(options, "cursor_param");
                            if value.is_empty() {
                                "cursor".to_string()
                            } else {
                                value
                            }
                        };
                        params.insert(cursor_param, cursor.clone());
                    }
                }
                _ => {}
            }
            let response = self.fetch_page(options, &params).await?;
            let items = Self::extract_items(&response, &items_path);
            if items.is_empty() {
                break;
            }
            let fetched = items.len();
            for item in &items {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                if let Some(doc) = self.item_doc(options, item, docs.len()) {
                    docs.push(doc);
                }
            }
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            match pagination.as_str() {
                "page" => {
                    if fetched < per_page {
                        break;
                    }
                    page += 1;
                }
                "offset" => {
                    let limit_param = Self::pagination_config(options, "limit_param");
                    let step = if limit_param.is_empty() {
                        per_page
                    } else {
                        per_page
                    };
                    if fetched < step {
                        break;
                    }
                    offset += step;
                }
                "cursor" => {
                    let has_next_field = Self::pagination_config(options, "has_next_page_field");
                    if !has_next_field.is_empty()
                        && response.get(&has_next_field).and_then(Value::as_bool) == Some(false)
                    {
                        break;
                    }
                    let path = Self::pagination_config(options, "next_cursor_path");
                    let next = if path.is_empty() {
                        None
                    } else {
                        Self::get_field(&response, &path).map(|value| text_value(&value))
                    };
                    let Some(next) = next.filter(|value| !value.is_empty()) else {
                        break;
                    };
                    if seen_cursors.iter().any(|seen| seen == &next) {
                        break;
                    }
                    seen_cursors.push(next.clone());
                    cursor = next;
                }
                _ => break,
            }
        }
        Ok(docs)
    }

    /// Validate URL/auth/content-field configuration with one page request.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let _ = self.url(options)?;
        let _ = Self::auth_headers(options)?;
        if string_list(&Self::get_opt(options, "config.content_fields")).is_empty() {
            bail!("rest_api: at least one content field must be configured (content_fields)");
        }
        let _ = self.fetch_page(options, &HashMap::new()).await?;
        Ok(())
    }

    /// List mapped records as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.collect(options).await? {
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "RestApi".into());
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

    /// Fetch mapped records as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.collect(options).await
    }
}


