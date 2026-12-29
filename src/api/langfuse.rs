//! Tenant-scoped Langfuse observability configuration.
//!
//! Mirrors the fixed RAGFlow v0.26.4 `langfuse_api.py` wire contract:
//! `GET/POST/PUT/DELETE /api/v1/langfuse/api-key` with `secret_key`,
//! `public_key` and `host`. Unlike the Python service, RayRAG validates the
//! credentials against Langfuse's public health/projects endpoints at save
//! time, caches `project_id`/`project_name` from that call, and serves the
//! cached entry on GET instead of making a blocking outbound auth call on
//! every read. The HTTP probe uses short connect/total timeouts so a mainland
//! China deployment without access to the configured host fails fast with the
//! upstream "Invalid Langfuse keys" message rather than hanging the request.

use crate::server::{AppState, AuthContext};
use anyhow::{Context, bail};
use axum::{
    Json,
    extract::{Extension, State},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

const LANGFUSE_PROBE_CONNECT_SECONDS: u64 = 5;
const LANGFUSE_PROBE_TOTAL_SECONDS: u64 = 10;
/// Placeholder returned in place of secret material. Any submitted value equal
/// to the mask (or empty) means "keep the stored credential".
const LANGFUSE_MASK: &str = "********";
const LANGFUSE_REDACTED_PLACEHOLDER: &str = "<redacted>";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LangfuseEntry {
    pub tenant_id: String,
    pub secret_key: String,
    pub public_key: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LangfuseUpdateRequest {
    #[serde(default)]
    pub secret_key: String,
    #[serde(default)]
    pub public_key: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

/// Public wire view of a stored Langfuse configuration. Secret material is
/// never serialized: callers get only a masked hint and a configured flag.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PublicLangfuseEntry {
    pub tenant_id: String,
    pub host: String,
    pub secret_key_configured: bool,
    pub public_key_configured: bool,
    pub secret_key_masked: String,
    pub public_key_masked: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
}

fn mask_secret(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 8 {
        return LANGFUSE_MASK.to_string();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{LANGFUSE_MASK}{tail}")
}

fn public_entry(entry: &LangfuseEntry) -> PublicLangfuseEntry {
    PublicLangfuseEntry {
        tenant_id: entry.tenant_id.clone(),
        host: entry.host.clone(),
        secret_key_configured: !entry.secret_key.is_empty(),
        public_key_configured: !entry.public_key.is_empty(),
        secret_key_masked: mask_secret(&entry.secret_key),
        public_key_masked: mask_secret(&entry.public_key),
        project_id: entry.project_id.clone(),
        project_name: entry.project_name.clone(),
    }
}

fn is_mask_placeholder(raw: &str, existing_masked: Option<&str>) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed == LANGFUSE_MASK
        || trimmed == LANGFUSE_REDACTED_PLACEHOLDER
        || existing_masked.is_some_and(|masked| trimmed == masked)
}

/// Resolve submitted credentials against the stored entry. Mask placeholders,
/// `<redacted>`, empty strings and missing fields keep the existing value;
/// a brand-new tenant still has to supply both keys and a host.
fn resolve_update(
    existing: Option<&LangfuseEntry>,
    update: &LangfuseUpdateRequest,
) -> Result<(String, String, String), String> {
    let resolve_key = |incoming: &str, stored: Option<&str>| -> Result<String, String> {
        let masked = stored.map(mask_secret);
        if is_mask_placeholder(incoming, masked.as_deref()) {
            stored
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .ok_or_else(|| "Missing required fields".to_string())
        } else {
            Ok(incoming.trim().to_string())
        }
    };
    let secret_key = resolve_key(
        &update.secret_key,
        existing.map(|entry| entry.secret_key.as_str()),
    )?;
    let public_key = resolve_key(
        &update.public_key,
        existing.map(|entry| entry.public_key.as_str()),
    )?;
    let host = if update.host.trim().is_empty() {
        existing
            .map(|entry| entry.host.clone())
            .filter(|host| !host.is_empty())
            .ok_or_else(|| "Missing required fields".to_string())?
    } else {
        update.host.trim().to_string()
    };
    Ok((secret_key, public_key, host))
}

async fn save_langfuse_entry<F, Fut>(
    store: &LangfuseStore,
    tenant_id: &str,
    update: &LangfuseUpdateRequest,
    probe: F,
) -> Result<PublicLangfuseEntry, String>
where
    F: FnOnce(String, String, String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(Option<String>, Option<String>)>>,
{
    let existing = store.get(tenant_id);
    let (secret_key, public_key, host) = resolve_update(existing.as_ref(), update)?;
    let (project_id, project_name) = probe(host.clone(), public_key.clone(), secret_key.clone())
        .await
        .map_err(|_| "Invalid Langfuse keys".to_string())?;
    let entry = store
        .upsert(
            tenant_id,
            &secret_key,
            &public_key,
            &host,
            project_id.as_deref(),
            project_name.as_deref(),
        )
        .map_err(|error| error.to_string())?;
    Ok(public_entry(&entry))
}

fn restrict_file_permissions(path: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to restrict permissions on '{}':", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Per-tenant Langfuse credentials persisted to an atomic JSON snapshot.
/// The store is tenant-keyed and never exposes another tenant's entry.
pub struct LangfuseStore {
    entries: RwLock<HashMap<String, LangfuseEntry>>,
    path: Option<PathBuf>,
    save_lock: Mutex<()>,
}

impl LangfuseStore {
    pub fn new(path: &str) -> anyhow::Result<Self> {
        let path = PathBuf::from(path);
        crate::persistence::restore_if_missing(&path)?;
        if path.exists() {
            restrict_file_permissions(&path)?;
        }
        let entries = match crate::persistence::load_json::<Vec<LangfuseEntry>>(&path)? {
            Some(rows) => rows
                .into_iter()
                .map(|row| (row.tenant_id.clone(), row))
                .collect(),
            None => HashMap::new(),
        };
        Ok(Self {
            entries: RwLock::new(entries),
            path: Some(path),
            save_lock: Mutex::new(()),
        })
    }

    pub fn in_memory() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            path: None,
            save_lock: Mutex::new(()),
        }
    }

    pub fn get(&self, tenant_id: &str) -> Option<LangfuseEntry> {
        self.entries.read().unwrap().get(tenant_id).cloned()
    }

    pub fn upsert(
        &self,
        tenant_id: &str,
        secret_key: &str,
        public_key: &str,
        host: &str,
        project_id: Option<&str>,
        project_name: Option<&str>,
    ) -> anyhow::Result<LangfuseEntry> {
        let entry = LangfuseEntry {
            tenant_id: tenant_id.to_string(),
            secret_key: secret_key.to_string(),
            public_key: public_key.to_string(),
            host: host.to_string(),
            project_id: project_id.map(str::to_string),
            project_name: project_name.map(str::to_string),
        };
        {
            let mut entries = self.entries.write().unwrap();
            entries.insert(tenant_id.to_string(), entry.clone());
        }
        self.persist()?;
        Ok(entry)
    }

    pub fn delete(&self, tenant_id: &str) -> anyhow::Result<bool> {
        let removed = self.entries.write().unwrap().remove(tenant_id).is_some();
        if removed {
            self.persist()?;
        }
        Ok(removed)
    }

    fn persist(&self) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let _guard = self.save_lock.lock().unwrap();
        let rows: Vec<_> = self.entries.read().unwrap().values().cloned().collect();
        crate::persistence::atomic_write(path, &serde_json::to_vec_pretty(&rows)?)
            .with_context(|| format!("Failed to persist Langfuse config '{}':", path.display()))?;
        restrict_file_permissions(path)
            .with_context(|| format!("Failed to persist Langfuse config '{}':", path.display()))
    }
}

/// Langfuse public-API probe. Verifies the credentials via
/// `GET {host}/api/public/health` and reads the first project from
/// `GET {host}/api/public/projects`, both with HTTP Basic auth
/// (`public_key:secret_key`), matching the Python `Langfuse.auth_check()` and
/// `langfuse.api.projects.get()` calls.
pub async fn probe_langfuse(
    host: &str,
    public_key: &str,
    secret_key: &str,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    let host = normalize_langfuse_host(host)?;
    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{public_key}:{secret_key}"))
    );
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(LANGFUSE_PROBE_CONNECT_SECONDS))
        .timeout(Duration::from_secs(LANGFUSE_PROBE_TOTAL_SECONDS))
        .build()?;

    let health_url = format!("{host}/api/public/health");
    let response = client
        .get(&health_url)
        .header(reqwest::header::AUTHORIZATION, &auth)
        .send()
        .await
        .with_context(|| format!("Failed to reach Langfuse health endpoint {health_url}"))?;
    if !response.status().is_success() {
        bail!("Invalid Langfuse keys");
    }

    let projects_url = format!("{host}/api/public/projects");
    let response = client
        .get(&projects_url)
        .header(reqwest::header::AUTHORIZATION, &auth)
        .send()
        .await
        .with_context(|| format!("Failed to reach Langfuse projects endpoint {projects_url}"))?;
    if !response.status().is_success() {
        return Ok((None, None));
    }
    let payload: serde_json::Value = response.json().await?;
    let first = payload
        .get("data")
        .and_then(serde_json::Value::as_array)
        .and_then(|projects| projects.first())
        .and_then(serde_json::Value::as_object);
    Ok((
        first
            .and_then(|project| project.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        first
            .and_then(|project| project.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
    ))
}

fn normalize_langfuse_host(host: &str) -> anyhow::Result<String> {
    let host = host.trim().trim_end_matches('/');
    if host.is_empty() {
        bail!("Missing required fields");
    }
    let with_scheme = if host.starts_with("http://") || host.starts_with("https://") {
        host.to_string()
    } else {
        format!("https://{host}")
    };
    let parsed = reqwest::Url::parse(&with_scheme).context("Invalid Langfuse host")?;
    if parsed.host_str().is_none() {
        bail!("Invalid Langfuse host");
    }
    Ok(with_scheme)
}

fn langfuse_error(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "code": 102, "message": message })),
    )
        .into_response()
}

/// GET `/api/v1/langfuse/api-key` — the stored tenant entry with only masked
/// key hints and configured flags, plus the project identity cached during the
/// last successful save.
pub async fn get_langfuse_api_key(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    match state.langfuse.get(&auth.user_id) {
        Some(entry) => Json(serde_json::json!({ "code": 0, "data": public_entry(&entry) })).into_response(),
        None => Json(serde_json::json!({
            "code": 0,
            "message": "Have not record any Langfuse keys."
        }))
        .into_response(),
    }
}

/// POST/PUT `/api/v1/langfuse/api-key` — validate, probe and upsert the
/// tenant's Langfuse credentials.
pub async fn set_langfuse_api_key(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Json(update): Json<LangfuseUpdateRequest>,
) -> Response {
    let tenant_id = update.tenant_id.as_deref().unwrap_or(&auth.user_id);
    if tenant_id != auth.user_id && !auth.is_admin {
        return langfuse_error("Tenant administrator access required");
    }
    let probe = |host: String, public_key: String, secret_key: String| async move {
        probe_langfuse(&host, &public_key, &secret_key).await
    };
    match save_langfuse_entry(&state.langfuse, tenant_id, &update, probe).await {
        Ok(entry) => Json(serde_json::json!({ "code": 0, "data": entry })).into_response(),
        Err(message) => langfuse_error(&message),
    }
}

/// DELETE `/api/v1/langfuse/api-key` — remove the tenant's stored entry.
pub async fn delete_langfuse_api_key(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    match state.langfuse.delete(&auth.user_id) {
        Ok(true) => Json(serde_json::json!({ "code": 0, "data": true })).into_response(),
        Ok(false) => Json(serde_json::json!({
            "code": 0,
            "message": "Have not record any Langfuse keys."
        }))
        .into_response(),
        Err(error) => langfuse_error(&error.to_string()),
    }
}


