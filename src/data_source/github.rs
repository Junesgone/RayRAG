//! GitHub data source connector — mirrors RAGFlow `common/data_source/github/`.
//!
//! Fetches repository files (Git trees + blobs API) and, when enabled, issues
//! and pull requests (with their comments) into `ConnectorDoc`s. Authentication
//! uses a GitHub personal access token (`Authorization: Bearer`).

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

fn urlencoding(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

/// Minimal GitHub REST client (PAT auth).
pub struct GitHubConnector {
    client: reqwest::Client,
}

impl Default for GitHubConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl GitHubConnector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("reqwest client"),
        }
    }

    fn api_base(&self, options: &SourceOptions) -> String {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty()
            || raw.eq_ignore_ascii_case("https://github.com")
            || raw.eq_ignore_ascii_case("http://github.com")
        {
            return "https://api.github.com".to_string();
        }
        if raw.ends_with("/api/v3") {
            return raw.to_string();
        }
        format!("{raw}/api/v3")
    }

    fn split_target(&self, options: &SourceOptions) -> Result<(String, String)> {
        let target = options.target.trim().trim_matches('/');
        let (owner, repo) = target
            .split_once('/')
            .filter(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("github: target must be owner/repo (for example acme/docs)")
            })?;
        Ok((owner.to_string(), repo.to_string()))
    }

    async fn get_json(&self, options: &SourceOptions, path: &str) -> Result<Value> {
        self.get_raw(options, path, false).await
    }

    async fn get_raw(&self, options: &SourceOptions, path: &str, raw: bool) -> Result<Value> {
        let url = format!("{}{path}", self.api_base(options));
        let mut request = self
            .client
            .get(&url)
            .header(
                "Accept",
                if raw {
                    "application/vnd.github.raw+json"
                } else {
                    "application/vnd.github+json"
                },
            )
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "RayRAG");
        if !options.token.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {}", options.token.trim()));
        }
        let response = request.send().await.context("github: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "github",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "github: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let text = String::from_utf8_lossy(&body);
        if raw {
            Ok(Value::String(text.to_string()))
        } else {
            serde_json::from_str(&text).with_context(|| "github: invalid JSON response")
        }
    }

    async fn repository(&self, options: &SourceOptions) -> Result<Value> {
        let (owner, repo) = self.split_target(options)?;
        self.get_json(options, &format!("/repos/{owner}/{repo}"))
            .await
    }

    /// Validate repository access and credentials.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        if options.token.trim().is_empty() {
            bail!("github: access token is required (config.credentials.github_access_token)");
        }
        let repo = self.repository(options).await?;
        if repo.get("full_name").and_then(Value::as_str).is_none() {
            bail!("github: repository response is missing full_name");
        }
        Ok(())
    }

    async fn default_branch(&self, options: &SourceOptions, repo: &Value) -> Result<String> {
        repo.get("default_branch")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("github: repository response is missing default_branch"))
    }

    async fn list_tree(
        &self,
        options: &SourceOptions,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Vec<Value>> {
        let value = self
            .get_json(
                options,
                &format!(
                    "/repos/{owner}/{repo}/git/trees/{}?recursive=1",
                    urlencoding(branch)
                ),
            )
            .await?;
        if value.get("truncated").and_then(Value::as_bool) == Some(true) {
            tracing::warn!(
                "github: repository tree response is truncated; fetching the first page of entries"
            );
        }
        Ok(value
            .get("tree")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    async fn fetch_blob(
        &self,
        options: &SourceOptions,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<u8>> {
        let value = self
            .get_json(options, &format!("/repos/{owner}/{repo}/git/blobs/{sha}"))
            .await?;
        let content = value
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let encoding = value
            .get("encoding")
            .and_then(Value::as_str)
            .unwrap_or("base64");
        if encoding == "base64" {
            let compact: String = content.chars().filter(|ch| !ch.is_whitespace()).collect();
            base64::engine::general_purpose::STANDARD
                .decode(compact.as_bytes())
                .context("github: blob content is not valid base64")
        } else if encoding == "utf-8" || encoding == "utf8" {
            Ok(content.as_bytes().to_vec())
        } else {
            bail!("github: unsupported blob encoding {encoding}");
        }
    }

    async fn paginated(
        &self,
        options: &SourceOptions,
        path: &str,
        max_items: usize,
    ) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut page = 1u32;
        loop {
            let separator = if path.contains('?') { '&' } else { '?' };
            let value = self
                .get_json(
                    options,
                    &format!("{path}{separator}per_page=100&page={page}"),
                )
                .await?;
            let items = value.as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                break;
            }
            let fetched = items.len();
            all.extend(items);
            if all.len() >= max_items.max(1) || fetched < 100 {
                break;
            }
            page += 1;
        }
        Ok(all)
    }

    async fn issue_comments(
        &self,
        options: &SourceOptions,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<String> {
        let comments = self
            .paginated(
                options,
                &format!("/repos/{owner}/{repo}/issues/{number}/comments"),
                100,
            )
            .await?;
        let mut text = String::new();
        for comment in comments {
            let author = comment
                .pointer("/user/login")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let body = comment
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !body.is_empty() {
                text.push_str(&format!("\n\n**{author}**: {body}"));
            }
        }
        Ok(text)
    }

    /// List repository files as remote entries (for the preview API).
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let (owner, repo) = self.split_target(options)?;
        let repository = self.repository(options).await?;
        let branch = self.default_branch(options, &repository).await?;
        let base = self.api_base(options);
        let tree = self.list_tree(options, &owner, &repo, &branch).await?;
        let mut files = Vec::new();
        for item in tree {
            if item.get("type").and_then(Value::as_str) != Some("blob") {
                continue;
            }
            if files.len() >= options.max_items.max(1) {
                break;
            }
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if path.is_empty() {
                continue;
            }
            let ext = std::path::Path::new(&path)
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let sha = item
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut metadata = HashMap::new();
            metadata.insert("type".into(), "CodeFile".into());
            metadata.insert("path".into(), path.clone());
            metadata.insert("sha".into(), sha.clone());
            files.push(crate::connectors::RemoteFile {
                id: format!("{base}/{owner}/{repo}/{path}"),
                name: path.clone(),
                path,
                extension: ext,
                size_bytes: item.get("size").and_then(Value::as_u64).unwrap_or_default(),
                updated_at: String::new(),
                fingerprint: sha,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch repository files plus optional issues / pull requests.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let (owner, repo) = self.split_target(options)?;
        let repository = self.repository(options).await?;
        let branch = self.default_branch(options, &repository).await?;
        let base = self.api_base(options);
        let max = options.max_items.max(1);
        let mut docs = Vec::new();
        let tree = self.list_tree(options, &owner, &repo, &branch).await?;
        for item in tree {
            if item.get("type").and_then(Value::as_str) != Some("blob") {
                continue;
            }
            if docs.len() >= max {
                break;
            }
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let sha = item
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if path.is_empty() {
                continue;
            }
            let ext = std::path::Path::new(&path)
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            match self.fetch_blob(options, &owner, &repo, &sha).await {
                Ok(bytes) => {
                    let blob = String::from_utf8_lossy(&bytes).to_string();
                    let mut metadata = HashMap::new();
                    metadata.insert("type".into(), "CodeFile".into());
                    metadata.insert("path".into(), path.clone());
                    docs.push(ConnectorDoc {
                        id: format!("{base}/{owner}/{repo}/{path}"),
                        blob,
                        source: DocumentSource::GitHub,
                        semantic_identifier: path,
                        extension: ext,
                        doc_updated_at: String::new(),
                        size_bytes: bytes.len(),
                        metadata,
                        raw_bytes: Some(bytes),
                    });
                }
                Err(error) => tracing::warn!("github: skip file {path}: {error:#}"),
            }
        }
        if options.include_merge_requests {
            let pulls = self
                .paginated(
                    options,
                    &format!("/repos/{owner}/{repo}/pulls?state=all"),
                    max,
                )
                .await?;
            for pull in pulls {
                if docs.len() >= max {
                    break;
                }
                let number = pull
                    .get("number")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                let title = pull
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let body = pull.get("body").and_then(Value::as_str).unwrap_or_default();
                let url = pull
                    .get("html_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let state = pull.get("state").and_then(Value::as_str).unwrap_or("open");
                let updated = pull
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let blob = format!("# {title}\n\n{body}");
                let mut metadata = HashMap::new();
                metadata.insert("type".into(), "PullRequest".into());
                metadata.insert("state".into(), state.to_string());
                metadata.insert("web_url".into(), url.to_string());
                docs.push(ConnectorDoc {
                    id: if url.is_empty() {
                        format!("pr-{number}")
                    } else {
                        url.to_string()
                    },
                    blob,
                    source: DocumentSource::GitHub,
                    semantic_identifier: format!("PR #{number}: {title}"),
                    extension: ".md".into(),
                    doc_updated_at: updated.to_string(),
                    size_bytes: title.len() + body.len(),
                    metadata,
                    raw_bytes: None,
                });
            }
        }
        if options.include_issues {
            let issues = self
                .paginated(
                    options,
                    &format!("/repos/{owner}/{repo}/issues?state=all"),
                    max,
                )
                .await?;
            for issue in issues {
                if issue.get("pull_request").is_some() {
                    continue;
                }
                if docs.len() >= max {
                    break;
                }
                let number = issue
                    .get("number")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                let title = issue
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let body = issue
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let url = issue
                    .get("html_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let state = issue.get("state").and_then(Value::as_str).unwrap_or("open");
                let updated = issue
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let comments = self
                    .issue_comments(options, &owner, &repo, number)
                    .await
                    .unwrap_or_default();
                let blob = format!("# {title}\n\n{body}{comments}");
                let mut metadata = HashMap::new();
                metadata.insert("type".into(), "Issue".into());
                metadata.insert("state".into(), state.to_string());
                metadata.insert("web_url".into(), url.to_string());
                docs.push(ConnectorDoc {
                    id: if url.is_empty() {
                        format!("issue-{number}")
                    } else {
                        url.to_string()
                    },
                    blob,
                    source: DocumentSource::GitHub,
                    semantic_identifier: format!("Issue #{number}: {title}"),
                    extension: ".md".into(),
                    doc_updated_at: updated.to_string(),
                    size_bytes: title.len() + body.len() + comments.len(),
                    metadata,
                    raw_bytes: None,
                });
            }
        }
        Ok(docs)
    }
}


