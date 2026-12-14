//! Azure OpenAI endpoint and credential helpers (upstream `AzureEmbed` and the
//! LiteLLM Azure provider used by chat).
//!
//! Azure deployments authenticate with an `api-key` header (not Bearer) and
//! require an `api-version` query parameter. The key field may be JSON
//! (`{"api_key": ..., "api_version": ...}`) like upstream
//! `_resolve_azure_credentials`, or a plain key string (default version
//! `2024-02-01`).

pub(crate) const DEFAULT_API_VERSION: &str = "2024-02-01";

pub(crate) fn is_azure_base(api_base: &str) -> bool {
    api_base.to_ascii_lowercase().contains("openai.azure.com")
}

/// Upstream `_resolve_azure_credentials`: JSON `{api_key, api_version}` or a
/// plain key string with the default API version.
pub(crate) fn resolve_key(raw: &str) -> (String, String) {
    if let Ok(serde_json::Value::Object(object)) =
        serde_json::from_str::<serde_json::Value>(raw.trim())
    {
        let key = object
            .get("api_key")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string();
        let version = object
            .get("api_version")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_API_VERSION)
            .to_string();
        return (key, version);
    }
    (raw.trim().to_string(), DEFAULT_API_VERSION.to_string())
}

/// `{base}` for the deployment's operation path. Accepts the Azure endpoint,
/// `/openai`, `/openai/deployments` or a full deployment base URL.
fn deployment_base(api_base: &str, model: &str) -> String {
    let base = api_base.trim().trim_end_matches('/');
    let lower = base.to_ascii_lowercase();
    let model = model.trim();
    if lower.contains("/openai/deployments/") {
        return base.to_string();
    }
    if lower.ends_with("/openai/deployments") {
        return format!("{base}/{model}");
    }
    if lower.ends_with("/openai") {
        return format!("{base}/deployments/{model}");
    }
    match base.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or(rest);
            if rest.contains('/') {
                format!("{base}/openai/deployments/{model}")
            } else {
                format!("{scheme}://{host}/openai/deployments/{model}")
            }
        }
        None => format!("{base}/openai/deployments/{model}"),
    }
}

/// Chat completions URL plus the Azure auth header (`api-key`, value).
pub(crate) fn chat_endpoint(
    api_base: &str,
    model: &str,
    raw_key: &str,
) -> (String, &'static str, String) {
    let (key, version) = resolve_key(raw_key);
    let url = format!(
        "{}/chat/completions?api-version={version}",
        deployment_base(api_base, model)
    );
    (url, "api-key", key)
}

/// Embeddings URL plus the Azure auth header (`api-key`, value).
pub(crate) fn embeddings_endpoint(
    api_base: &str,
    model: &str,
    raw_key: &str,
) -> (String, &'static str, String) {
    let (key, version) = resolve_key(raw_key);
    let url = format!(
        "{}/embeddings?api-version={version}",
        deployment_base(api_base, model)
    );
    (url, "api-key", key)
}


