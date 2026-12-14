//! MWS GPT Model Hub helpers — RAGFlow v0.27.2 `rag/llm/mws_utils.py`.
//!
//! The MWS provider is addressed by a project-root URL of the form
//! `https://gpt.mwsapis.ru/projects/<project>`; these helpers validate and
//! normalize that root, build endpoint URLs relative to it and normalize the
//! bearer token.

use crate::Result;

/// Validate and normalize an MWS GPT Model Hub project-root URL.
pub fn normalize_mws_project_url(base_url: Option<&str>) -> Result<String> {
    let value = base_url.unwrap_or_default().trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(value).ok();
    let Some(parsed) = parsed else {
        anyhow::bail!(
            "MWS API URL must be a project root in the form https://gpt.mwsapis.ru/projects/<project>"
        );
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none_or(str::is_empty)
        || parsed.host().is_none()
    {
        anyhow::bail!(
            "MWS API URL must be a project root in the form https://gpt.mwsapis.ru/projects/<project>"
        );
    }
    let path_parts: Vec<&str> = parsed.path().trim_matches('/').split('/').collect();
    if path_parts.len() != 2 || path_parts[0] != "projects" || path_parts[1].is_empty() {
        anyhow::bail!(
            "MWS API URL must be a project root in the form https://gpt.mwsapis.ru/projects/<project>"
        );
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        anyhow::bail!(
            "MWS API URL must not contain credentials, parameters, a query string, or a fragment"
        );
    }
    let project = path_parts[1].to_owned();
    let mut normalized = parsed;
    normalized.set_path(&format!("/projects/{project}"));
    Ok(normalized.to_string())
}

/// Build an MWS API endpoint relative to a validated project root.
pub fn mws_api_url(base_url: Option<&str>, endpoint: &str) -> Result<String> {
    Ok(format!(
        "{}/{}",
        normalize_mws_project_url(base_url)?,
        endpoint.trim_matches('/')
    ))
}

/// If `base_url` is a valid MWS project root, build the endpoint URL under it
/// (`openai/v1/chat/completions`, `openai/v1/embeddings`, `cohere/v2/rerank`, ...);
/// otherwise `None`, so callers keep their own URL rules.
pub fn mws_endpoint_if_project(base_url: &str, endpoint: &str) -> Option<String> {
    normalize_mws_project_url(Some(base_url))
        .ok()
        .map(|root| format!("{root}/{}", endpoint.trim_start_matches('/')))
}

/// Return a normalized MWS bearer token or reject an empty value.
pub fn require_mws_token(token: Option<&str>) -> Result<String> {
    let value = token.unwrap_or_default().trim();
    if value.is_empty() {
        anyhow::bail!("MWS Token is required");
    }
    Ok(value.to_owned())
}


