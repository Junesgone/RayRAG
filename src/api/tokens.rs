//! RAGFlow public API tokens — `api/apps/restful_apis/system_api.py`
//! (`list_token` / `new_token` / `rm`) and the `APIToken` row they persist.
//!
//! RAGFlow stores one row per issued token with a composite `(tenant_id, token)`
//! key plus the sibling `beta` secret:
//!
//! ```text
//! tenant_id, token, dialog_id, source, beta, create_time, create_date,
//! update_time, update_date
//! ```
//!
//! `beta` is the credential the embedded/share surfaces use: the embed URL
//! carries `?auth=<beta>`, `utils/request.ts` sends it as
//! `Authorization: Bearer <beta>`, and `login_required(auth_types=AUTH_BETA)`
//! resolves it back to the owning user through `APIToken.query(beta=...)`.
//!
//! Two upstream behaviours are load-bearing and reproduced here:
//! * `list_token` **backfills** a missing `beta` on every listed row (legacy
//!   rows predate the column) and persists it, because the frontend's embed
//!   flow refuses to open without a `beta` value;
//! * `list_token`/`new_token` resolve the **owner** tenant
//!   (`[tenant for tenant in tenants if tenant.role == "owner"][0]`), while
//!   `rm` uses `tenants[0]` — RayRAG reads the owner tenant in all three and
//!   records the deviation, since upstream's `tenants[0]` is an unordered pick
//!   from the same membership set and the two coincide for a personal account.

use crate::server::{AppState, AuthContext};
use anyhow::Context;
use axum::{
    Json,
    extract::{Extension, Path, State},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
};

/// `APIToken` row (`api/db/db_models.py`). `update_time`/`update_date` stay
/// null on a freshly issued token, exactly like the `new_token` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiToken {
    pub tenant_id: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub beta: String,
    pub create_time: u64,
    pub create_date: String,
    #[serde(default)]
    pub update_time: Option<u64>,
    #[serde(default)]
    pub update_date: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ApiTokenSnapshot {
    api_tokens: Vec<ApiToken>,
}

/// `source` markers for RayRAG's `sk-...` personal keys. Upstream RAGFlow
/// tokens have `source = None` and carry a `ragflow-...` token plus a 32-char
/// beta; personal/admin keys reuse the same persisted table so they survive
/// restarts and are accepted by the shared auth middleware.
pub const SOURCE_PERSONAL_API_KEY: &str = "self_api_key";
pub const SOURCE_ADMIN_API_KEY: &str = "admin_api_key";
pub const SOURCE_LEGACY_NEW_API_KEY: &str = "new_api_key";

pub struct ApiTokenStore {
    tokens: RwLock<Vec<ApiToken>>,
    path: Option<PathBuf>,
    save_lock: Mutex<()>,
}

impl ApiTokenStore {
    pub fn new(path: &str) -> anyhow::Result<Self> {
        let path = PathBuf::from(path);
        crate::persistence::restore_if_missing(&path)?;
        if path.exists() {
            restrict_permissions(&path)?;
        }
        let tokens = if path.exists() {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("Failed to read API tokens '{}':", path.display()))?;
            serde_json::from_slice::<ApiTokenSnapshot>(&bytes)
                .with_context(|| format!("Failed to parse API tokens '{}':", path.display()))?
                .api_tokens
        } else {
            Vec::new()
        };
        let store = Self {
            tokens: RwLock::new(tokens),
            path: Some(path),
            save_lock: Mutex::new(()),
        };
        store.persist_current()?;
        Ok(store)
    }

    pub fn in_memory() -> Self {
        Self {
            tokens: RwLock::new(Vec::new()),
            path: None,
            save_lock: Mutex::new(()),
        }
    }

    fn persist(&self, tokens: &[ApiToken]) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        crate::persistence::atomic_write(
            path,
            &serde_json::to_vec_pretty(&ApiTokenSnapshot {
                api_tokens: tokens.to_vec(),
            })?,
        )?;
        restrict_permissions(path)
    }

    fn persist_current(&self) -> anyhow::Result<()> {
        let tokens = self.tokens.read().unwrap().clone();
        self.persist(&tokens)
    }

    /// Rows of one tenant in insertion order (upstream queries by `tenant_id`).
    pub fn list_for_tenant(&self, tenant_id: &str) -> Vec<ApiToken> {
        self.tokens
            .read()
            .unwrap()
            .iter()
            .filter(|token| token.tenant_id == tenant_id)
            .cloned()
            .collect()
    }

    /// `APIToken.query(beta=<value>)` — the AUTH_BETA lookup.
    pub fn tenant_for_beta(&self, beta: &str) -> Option<String> {
        if beta.is_empty() {
            return None;
        }
        self.tokens
            .read()
            .unwrap()
            .iter()
            .find(|token| token.beta == beta)
            .map(|token| token.tenant_id.clone())
    }

    /// `APIToken.query(token=<token>)` — the AUTH_API lookup. Upstream accepts
    /// both the legacy `ragflow-...` token and its beta secret as Bearer
    /// credentials; RayRAG's personal `sk-...` keys are stored in the same
    /// table and resolve through the same path.
    pub fn tenant_for_token(&self, token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        self.tokens
            .read()
            .unwrap()
            .iter()
            .find(|row| row.token == token)
            .map(|row| row.tenant_id.clone())
    }

    /// Rows owned by one tenant whose `source` is one of `sources`.
    pub fn list_for_tenant_source(&self, tenant_id: &str, sources: &[&str]) -> Vec<ApiToken> {
        self.tokens
            .read()
            .unwrap()
            .iter()
            .filter(|row| {
                row.tenant_id == tenant_id
                    && row
                        .source
                        .as_deref()
                        .is_some_and(|source| sources.contains(&source))
            })
            .cloned()
            .collect()
    }

    /// Issue and persist a RayRAG personal API key (`sk-<uuid>`).
    pub fn issue_personal_key(&self, tenant_id: &str, source: &str) -> anyhow::Result<ApiToken> {
        let row = ApiToken {
            tenant_id: tenant_id.to_string(),
            token: format!("sk-{}", uuid::Uuid::new_v4()),
            dialog_id: None,
            source: Some(source.to_string()),
            beta: new_beta(),
            create_time: now_ms(),
            create_date: now_date(),
            update_time: None,
            update_date: None,
        };
        self.insert(row)
    }

    /// Delete one of the tenant's keys, but only when its source matches the
    /// endpoint's allowed set (so `/system/api_keys` cannot revoke upstream
    /// tokens or keys issued by another admin surface).
    pub fn delete_with_sources(
        &self,
        tenant_id: &str,
        token: &str,
        sources: &[&str],
    ) -> anyhow::Result<bool> {
        let _save_guard = self.save_lock.lock().unwrap();
        let mut guard = self.tokens.write().unwrap();
        let previous = guard.clone();
        guard.retain(|row| {
            !(row.tenant_id == tenant_id
                && row.token == token
                && row
                    .source
                    .as_deref()
                    .is_some_and(|source| sources.contains(&source)))
        });
        let removed = guard.len() != previous.len();
        if removed {
            if let Err(error) = self.persist(&guard) {
                *guard = previous;
                return Err(error);
            }
        }
        Ok(removed)
    }

    pub fn insert(&self, token: ApiToken) -> anyhow::Result<ApiToken> {
        let _save_guard = self.save_lock.lock().unwrap();
        let mut guard = self.tokens.write().unwrap();
        guard.push(token.clone());
        if let Err(error) = self.persist(&guard) {
            guard.pop();
            return Err(error);
        }
        Ok(token)
    }

    /// `list_token` backfill: rewrite every row that has no `beta` yet.
    pub fn backfill_beta(&self, rows: &mut [ApiToken]) -> anyhow::Result<()> {
        let mut updated: Vec<ApiToken> = Vec::new();
        for row in rows.iter_mut() {
            if !row.beta.is_empty() {
                continue;
            }
            row.beta = new_beta();
            updated.push(row.clone());
        }
        if updated.is_empty() {
            return Ok(());
        }
        let _save_guard = self.save_lock.lock().unwrap();
        {
            let mut guard = self.tokens.write().unwrap();
            for row in &updated {
                if let Some(existing) = guard
                    .iter_mut()
                    .find(|token| token.tenant_id == row.tenant_id && token.token == row.token)
                {
                    existing.beta = row.beta.clone();
                }
            }
        }
        let snapshot = self.tokens.read().unwrap().clone();
        self.persist(&snapshot)
    }

    /// `APITokenService.filter_delete([tenant_id == t, token == token])`.
    pub fn delete(&self, tenant_id: &str, token: &str) -> anyhow::Result<bool> {
        let _save_guard = self.save_lock.lock().unwrap();
        let mut guard = self.tokens.write().unwrap();
        let previous = guard.clone();
        guard.retain(|row| !(row.tenant_id == tenant_id && row.token == token));
        let removed = guard.len() != previous.len();
        if removed {
            if let Err(error) = self.persist(&guard) {
                *guard = previous;
                return Err(error);
            }
        }
        Ok(removed)
    }

    /// Revoke every API credential owned by a tenant (used when an account is
    /// disabled or deleted, and after an administrator password reset).
    pub fn delete_for_tenant(&self, tenant_id: &str) -> anyhow::Result<usize> {
        let _save_guard = self.save_lock.lock().unwrap();
        let mut guard = self.tokens.write().unwrap();
        let previous = guard.clone();
        guard.retain(|row| row.tenant_id != tenant_id);
        let removed = previous.len().saturating_sub(guard.len());
        if removed > 0 && let Err(error) = self.persist(&guard) {
            *guard = previous;
            return Err(error);
        }
        Ok(removed)
    }
}

/// API tokens are credentials: keep the persisted snapshot unreadable to other
/// local users even if the process umask or an older file was permissive.
fn restrict_permissions(path: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

impl Default for ApiTokenStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

/// `generate_confirmation_token()` — upstream mints `ragflow-<urlsafe token>`.
fn new_token() -> String {
    format!("ragflow-{}", uuid::Uuid::new_v4().simple())
}

/// `generate_confirmation_token().replace("ragflow-", "")[:32]` — the beta
/// secret is the first 32 characters of the token without its prefix.
fn new_beta() -> String {
    let digest = uuid::Uuid::new_v4().simple().to_string().replace('-', "");
    digest.repeat(2).chars().take(32).collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or_default()
}

fn now_date() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// `get_data_error_result(message="Tenant not found!")`.
fn tenant_not_found() -> Response {
    Json(serde_json::json!({
        "code": 102,
        "message": "Tenant not found!",
        "data": null,
    }))
    .into_response()
}

/// The **owner** tenant of the calling user, mirroring
/// `[tenant for tenant in tenants if tenant.role == "owner"][0]`. RayRAG's
/// `TenantStore::list_for_user` always publishes the personal tenant, so this
/// only fails when a caller has no membership at all.
fn owner_tenant(state: &AppState, user_id: &str) -> Option<String> {
    let memberships = state.tenants.list_for_user(user_id);
    memberships
        .iter()
        .find(|membership| membership.role == crate::kb::TenantRole::Owner)
        .or_else(|| memberships.first())
        .map(|membership| membership.tenant_id.clone())
}

/// `GET /api/v1/system/tokens` — the caller tenant's API tokens, with the
/// upstream `beta` backfill for rows created before the column existed.
pub async fn list_tokens(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some(tenant_id) = owner_tenant(&state, &auth.user_id) else {
        return tenant_not_found();
    };
    // `/system/tokens` is the RAGFlow APIToken list (source None). RayRAG's
    // personal/admin `sk-` keys share the table for authentication but are
    // managed by `/system/api_keys` and `/admin/users/{username}/keys`.
    let mut rows: Vec<ApiToken> = state
        .api_tokens
        .list_for_tenant(&tenant_id)
        .into_iter()
        .filter(|row| row.source.is_none())
        .collect();
    if let Err(error) = state.api_tokens.backfill_beta(&mut rows) {
        return Json(serde_json::json!({
            "code": 500,
            "message": error.to_string(),
            "data": null,
        }))
        .into_response();
    }
    Json(serde_json::json!({ "code": 0, "data": rows })).into_response()
}

/// `POST /api/v1/system/tokens` — issue a token plus its beta secret. Upstream
/// reads no request body here (the frontend's optional `{canvasId}` payload is
/// ignored in this release), so neither does RayRAG.
pub async fn create_token(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some(tenant_id) = owner_tenant(&state, &auth.user_id) else {
        return tenant_not_found();
    };
    let token = ApiToken {
        tenant_id,
        token: new_token(),
        dialog_id: None,
        source: None,
        beta: new_beta(),
        create_time: now_ms(),
        create_date: now_date(),
        update_time: None,
        update_date: None,
    };
    match state.api_tokens.insert(token) {
        // `if not APITokenService.save(**obj): return get_data_error_result(message="Fail to new a dialog!")`
        Ok(row) => Json(serde_json::json!({ "code": 0, "data": row })).into_response(),
        Err(error) => Json(serde_json::json!({
            "code": 102,
            "message": format!("Fail to new a dialog! {error}"),
            "data": null,
        }))
        .into_response(),
    }
}

/// `DELETE /api/v1/system/tokens/{token}` — remove one of the caller tenant's
/// tokens and answer `true`.
pub async fn delete_token(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(token): Path<String>,
) -> Response {
    let Some(tenant_id) = owner_tenant(&state, &auth.user_id) else {
        return tenant_not_found();
    };
    match state.api_tokens.delete(&tenant_id, &token) {
        Ok(_) => Json(serde_json::json!({ "code": 0, "data": true })).into_response(),
        Err(error) => Json(serde_json::json!({
            "code": 500,
            "message": error.to_string(),
            "data": null,
        }))
        .into_response(),
    }
}

/// Request body of the personal-API-key fixture (`POST /system/api_keys`).
/// Upstream's token endpoint has no body; RayRAG accepts this shape only for the
/// legacy alias so older clients keep working.
#[derive(Debug, Default, Deserialize)]
pub struct LegacyApiKeyRequest {
    #[serde(default)]
    pub name: Option<String>,
}


