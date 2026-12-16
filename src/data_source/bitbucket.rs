//! Bitbucket Cloud data source connector — mirrors RAGFlow
//! `common/data_source/bitbucket/`.
//!
//! Indexes pull requests across selected repositories (or a whole workspace),
//! authenticating with an account email + API token (HTTP Basic) and mapping
//! each pull request to a Markdown `ConnectorDoc`.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Bitbucket Cloud REST client (email + API token).
pub struct BitbucketConnector {
    client: reqwest::Client,
}

impl Default for BitbucketConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl BitbucketConnector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("reqwest client"),
        }
    }

    fn base(&self, options: &SourceOptions) -> String {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty() || raw.eq_ignore_ascii_case("https://bitbucket.org") {
            return "https://api.bitbucket.org/2.0".to_string();
        }
        if raw.ends_with("/2.0") {
            return raw.to_string();
        }
        format!("{raw}/2.0")
    }

    fn workspace(&self, options: &SourceOptions) -> Result<String> {
        let workspace = options.target.trim().trim_matches('/');
        if workspace.is_empty() {
            bail!("bitbucket: workspace is required (config.workspace)");
        }
        Ok(workspace.to_string())
    }

    fn basic_auth_header(&self, options: &SourceOptions) -> Result<String> {
        let raw = options.token.trim();
        if raw.is_empty() {
            bail!(
                "bitbucket: account email and API token are required (config.credentials.bitbucket_account_email / bitbucket_api_token)"
            );
        }
        if !raw.contains(':') {
            bail!("bitbucket: credentials must be email:api_token");
        }
        Ok(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
        ))
    }

    async fn get(&self, options: &SourceOptions, url: &str) -> Result<Value> {
        let auth = self.basic_auth_header(options)?;
        let response = self
            .client
            .get(url)
            .header("Authorization", auth)
            .header("Accept", "application/json")
            .send()
            .await
            .context("bitbucket: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "bitbucket",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "bitbucket: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("bitbucket: invalid JSON response")
    }

    async fn paginated(
        &self,
        options: &SourceOptions,
        first_url: String,
        max_items: usize,
    ) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut url = first_url;
        let mut guard = 0usize;
        while !url.is_empty() && guard < 100 {
            guard += 1;
            let value = self.get(options, &url).await?;
            let values = value
                .get("values")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if values.is_empty() {
                break;
            }
            all.extend(values);
            if all.len() >= max_items.max(1) {
                break;
            }
            url = value
                .get("next")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        Ok(all)
    }

    async fn target_repositories(&self, options: &SourceOptions) -> Result<Vec<String>> {
        let workspace = self.workspace(options)?;
        let configured = options
            .extra
            .get("config.repository_slugs")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !configured.is_empty() {
            return Ok(configured);
        }
        let project_filter = options
            .extra
            .get("config.projects")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let base = self.base(options);
        let mut url = format!(
            "{base}/repositories/{}?pagelen=100&sort=full_name",
            workspace
        );
        if let Some(project) = project_filter.first() {
            url.push_str(&format!(
                "&q=project.key%3D%22{}%22",
                project.replace(' ', "%20")
            ));
        }
        let repos = self
            .paginated(options, url, options.max_items.max(1))
            .await?;
        let mut slugs: Vec<String> = Vec::new();
        for repo in repos {
            if let Some(project) = repo.pointer("/project/key").and_then(Value::as_str)
                && !project_filter.is_empty()
                && !project_filter.iter().any(|key| key == project)
            {
                continue;
            }
            if let Some(slug) = repo.get("slug").and_then(Value::as_str)
                && !slug.is_empty()
                && !slugs.contains(&slug.to_string())
            {
                slugs.push(slug.to_string());
            }
        }
        Ok(slugs)
    }

    /// Validate credentials and workspace access.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let workspace = self.workspace(options)?;
        let _ = self.basic_auth_header(options)?;
        let url = format!(
            "{}/repositories/{workspace}?pagelen=1&fields=pagelen",
            self.base(options)
        );
        let _ = self.get(options, &url).await?;
        Ok(())
    }

    async fn pull_requests(
        &self,
        options: &SourceOptions,
        workspace: &str,
        repo: &str,
    ) -> Result<Vec<Value>> {
        let base = self.base(options);
        let url = format!(
            "{base}/repositories/{workspace}/{repo}/pullrequests?pagelen=50&q=state%3D%22OPEN%22%20OR%20state%3D%22MERGED%22%20OR%20state%3D%22DECLINED%22"
        );
        self.paginated(options, url, options.max_items.max(1)).await
    }

    /// List pull requests as remote entries (for the preview API).
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let workspace = self.workspace(options)?;
        let repos = self.target_repositories(options).await?;
        let mut files = Vec::new();
        for repo in repos {
            for pr in self.pull_requests(options, &workspace, &repo).await? {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let id = pr.get("id").and_then(Value::as_u64).unwrap_or_default();
                let title = pr
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Pull request");
                let link = pr
                    .pointer("/links/html/href")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("https://bitbucket.org/{workspace}/{repo}/pull-requests/{id}")
                    });
                let mut metadata = HashMap::new();
                metadata.insert("type".into(), "PullRequest".into());
                metadata.insert("workspace".into(), workspace.clone());
                metadata.insert("repository".into(), repo.clone());
                metadata.insert("web_url".into(), link.clone());
                files.push(crate::connectors::RemoteFile {
                    id: format!("bitbucket:{workspace}:{repo}:pr:{id}"),
                    name: format!("#{id}: {title}"),
                    path: format!("{repo}#{id}"),
                    extension: ".md".into(),
                    size_bytes: 0,
                    updated_at: pr
                        .get("updated_on")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    fingerprint: pr
                        .get("updated_on")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    metadata,
                });
            }
        }
        Ok(files)
    }

    /// Fetch pull requests as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let workspace = self.workspace(options)?;
        let repos = self.target_repositories(options).await?;
        let max = options.max_items.max(1);
        let mut docs = Vec::new();
        for repo in repos {
            for pr in self.pull_requests(options, &workspace, &repo).await? {
                if docs.len() >= max {
                    break;
                }
                let pr_id = pr.get("id").and_then(Value::as_u64).unwrap_or_default();
                let title = pr
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("PR {pr_id}"));
                let description = pr
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let state = pr.get("state").and_then(Value::as_str).unwrap_or_default();
                let draft = pr.get("draft").and_then(Value::as_bool).unwrap_or(false);
                let author = pr
                    .pointer("/author/display_name")
                    .and_then(Value::as_str)
                    .or_else(|| pr.pointer("/author/nickname").and_then(Value::as_str))
                    .unwrap_or("unknown");
                let reviewers: Vec<&str> = pr
                    .get("reviewers")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                item.get("display_name")
                                    .and_then(Value::as_str)
                                    .or_else(|| item.get("nickname").and_then(Value::as_str))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let source_branch = pr
                    .pointer("/source/branch/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let destination_branch = pr
                    .pointer("/destination/branch/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let link = pr
                    .pointer("/links/html/href")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("https://bitbucket.org/{workspace}/{repo}/pull-requests/{pr_id}")
                    });
                let created = pr
                    .get("created_on")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let updated = pr
                    .get("updated_on")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut blob = format!(
                    "Pull Request Information:\n- Pull Request ID: {pr_id}\n- Title: {title}\n- State: {} {}\n",
                    if state.is_empty() { "N/A" } else { state },
                    if draft { "(Draft)" } else { "" }
                );
                if state == "DECLINED" {
                    let reason = pr.get("reason").and_then(Value::as_str).unwrap_or("N/A");
                    blob.push_str(&format!("- Reason: {reason}\n"));
                }
                blob.push_str(&format!(
                    "- Author: {author}\n- Reviewers: {}\n- Branch: {source_branch} -> {destination_branch}\n- Created: {}\n- Updated: {}",
                    if reviewers.is_empty() { "N/A".to_string() } else { reviewers.join(", ") },
                    created.split('T').next().unwrap_or("N/A"),
                    updated.split('T').next().unwrap_or("N/A"),
                ));
                if !description.is_empty() {
                    blob.push_str(&format!("\n\nDescription:\n{description}"));
                }
                let mut metadata = HashMap::new();
                metadata.insert("object_type".into(), "PullRequest".into());
                metadata.insert("workspace".into(), workspace.clone());
                metadata.insert("repository".into(), repo.clone());
                metadata.insert("pr_key".into(), format!("{workspace}/{repo}#{pr_id}"));
                metadata.insert("id".into(), pr_id.to_string());
                metadata.insert("title".into(), title.clone());
                metadata.insert("state".into(), state.to_string());
                metadata.insert("draft".into(), draft.to_string());
                metadata.insert("link".into(), link.clone());
                metadata.insert("author".into(), author.to_string());
                metadata.insert("reviewers".into(), reviewers.join(", "));
                metadata.insert("source_branch".into(), source_branch.to_string());
                metadata.insert("destination_branch".into(), destination_branch.to_string());
                metadata.insert("created_on".into(), created.to_string());
                metadata.insert("updated_on".into(), updated.to_string());
                docs.push(ConnectorDoc {
                    id: format!("bitbucket:{workspace}:{repo}:pr:{pr_id}"),
                    blob,
                    source: DocumentSource::Bitbucket,
                    semantic_identifier: format!("#{pr_id}: {title}"),
                    extension: ".md".into(),
                    doc_updated_at: updated.to_string(),
                    size_bytes: 0,
                    metadata,
                    raw_bytes: None,
                });
            }
            if docs.len() >= max {
                break;
            }
        }
        for doc in &mut docs {
            doc.size_bytes = doc.blob.len();
        }
        Ok(docs)
    }
}


