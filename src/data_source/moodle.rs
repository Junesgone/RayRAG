//! Moodle data source connector — mirrors RAGFlow `moodle_connector.py`.
//!
//! Uses the Moodle REST web service (`/webservice/rest/server.php`) with a
//! token to enumerate enrolled courses and course contents, then maps
//! resources, pages, assignments/quizzes, forums and books to documents.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Moodle REST web-service client.
pub struct MoodleConnector {
    client: reqwest::Client,
}

impl Default for MoodleConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn html_to_text(input: &str) -> String {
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

fn mtime(value: Option<&Value>) -> String {
    let seconds = value.and_then(|v| v.as_i64()).unwrap_or(0);
    if seconds <= 0 {
        String::new()
    } else {
        chrono::DateTime::from_timestamp(seconds, 0)
            .map(|time| time.to_rfc3339())
            .unwrap_or_default()
    }
}

fn file_ext(name: &str, fallback: &str) -> String {
    match std::path::Path::new(name).extension() {
        Some(ext) => format!(".{}", ext.to_string_lossy()),
        None => fallback.to_string(),
    }
}

impl MoodleConnector {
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

    fn moodle_url(&self, options: &SourceOptions) -> Result<String> {
        let raw = Self::get_opt(options, "config.moodle_url");
        let raw = if raw.is_empty() {
            options.url.trim().to_string()
        } else {
            raw
        };
        if raw.is_empty() {
            bail!("moodle: moodle_url is required (config.moodle_url)");
        }
        Ok(raw.trim_end_matches('/').to_string())
    }

    fn token(&self, options: &SourceOptions) -> Result<String> {
        let token = {
            let primary = Self::get_opt(options, "config.credentials.moodle_token");
            if primary.is_empty() {
                options.token.trim().to_string()
            } else {
                primary
            }
        };
        if token.is_empty() {
            bail!("moodle: API token is required (config.credentials.moodle_token)");
        }
        Ok(token)
    }

    async fn call(
        &self,
        options: &SourceOptions,
        function: &str,
        params: &[(&str, &str)],
    ) -> Result<Value> {
        let base = self.moodle_url(options)?;
        let token = self.token(options)?;
        let mut query: Vec<(&str, &str)> = vec![
            ("wstoken", token.as_str()),
            ("wsfunction", function),
            ("moodlewsrestformat", "json"),
        ];
        query.extend_from_slice(params);
        let response = self
            .client
            .get(format!("{base}/webservice/rest/server.php"))
            .query(&query)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("moodle: {function} request failed"))?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "moodle",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "moodle: {function} returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let value: Value = serde_json::from_slice(&body)
            .with_context(|| format!("moodle: invalid {function} JSON"))?;
        if value.get("exception").is_some() || value.get("errorcode").is_some() {
            let error = value
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| value.get("error").and_then(Value::as_str))
                .unwrap_or("unknown error");
            bail!("moodle: {function} failed: {error}");
        }
        Ok(value)
    }

    async fn download(&self, options: &SourceOptions, url: &str) -> Result<Vec<u8>> {
        let token = self.token(options)?;
        let target = if url.contains("token=") {
            url.to_string()
        } else {
            let separator = if url.contains('?') { '&' } else { '?' };
            format!("{url}{separator}token={token}")
        };
        let response = self
            .client
            .get(&target)
            .send()
            .await
            .context("moodle: download failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "moodle",
        )
        .await?;
        if !status.is_success() {
            bail!("moodle: download returned {}", status.as_u16());
        }
        Ok(body)
    }

    fn base_metadata(
        course: &Value,
        section: &Value,
        module: &Value,
        moodle_url: &str,
    ) -> HashMap<String, String> {
        let mut metadata = HashMap::new();
        metadata.insert("moodle_url".into(), moodle_url.to_string());
        metadata.insert(
            "course_id".into(),
            course.get("id").map(|v| v.to_string()).unwrap_or_default(),
        );
        metadata.insert(
            "course_name".into(),
            course
                .get("fullname")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        metadata.insert(
            "course_shortname".into(),
            course
                .get("shortname")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        metadata.insert(
            "section_id".into(),
            section.get("id").map(|v| v.to_string()).unwrap_or_default(),
        );
        metadata.insert(
            "section_name".into(),
            section
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        metadata.insert(
            "section_number".into(),
            section
                .get("section")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        metadata.insert(
            "module_id".into(),
            module.get("id").map(|v| v.to_string()).unwrap_or_default(),
        );
        metadata.insert(
            "module_name".into(),
            module
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        metadata.insert(
            "module_type".into(),
            module
                .get("modname")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        metadata.insert(
            "module_instance".into(),
            module
                .get("instance")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        metadata.insert(
            "time_created".into(),
            module
                .get("timecreated")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        metadata.insert(
            "time_modified".into(),
            module
                .get("timemodified")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        metadata.insert(
            "visible".into(),
            module
                .get("visible")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        metadata
    }

    async fn module_doc(
        &self,
        options: &SourceOptions,
        moodle_url: &str,
        course: &Value,
        section: &Value,
        module: &Value,
    ) -> Option<ConnectorDoc> {
        let modname = module
            .get("modname")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let module_id = module.get("id").map(|v| v.to_string()).unwrap_or_default();
        let course_name = course
            .get("fullname")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let section_name = section
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let module_name = module
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let contents = module
            .get("contents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let first_content = contents.first().cloned().unwrap_or(Value::Null);
        let file_url = first_content
            .get("fileurl")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let ts = mtime(
            module
                .get("timemodified")
                .or_else(|| module.get("timecreated")),
        );
        match modname {
            "label" | "url" => None,
            "resource" => {
                let filename = first_content
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or("resource");
                if file_url.is_empty() {
                    return None;
                }
                let bytes = match self.download(options, file_url).await {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        tracing::warn!("moodle: resource download failed: {error:#}");
                        return None;
                    }
                };
                let mut metadata = Self::base_metadata(course, section, module, moodle_url);
                metadata.insert("file_url".into(), file_url.to_string());
                metadata.insert("file_name".into(), filename.to_string());
                metadata.insert(
                    "file_size".into(),
                    first_content
                        .get("filesize")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| bytes.len().to_string()),
                );
                metadata.insert(
                    "file_type".into(),
                    first_content
                        .get("mimetype")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                );
                Some(ConnectorDoc {
                    id: format!("moodle_resource_{module_id}"),
                    semantic_identifier: format!("{course_name} / {section_name} / {filename}"),
                    extension: file_ext(filename, ".bin"),
                    size_bytes: bytes.len(),
                    blob: String::from_utf8_lossy(&bytes).to_string(),
                    source: DocumentSource::Moodle,
                    doc_updated_at: ts,
                    metadata,
                    raw_bytes: Some(bytes),
                })
            }
            "page" => {
                let filename = first_content
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or("page.html");
                if file_url.is_empty() {
                    return None;
                }
                let bytes = match self.download(options, file_url).await {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        tracing::warn!("moodle: page download failed: {error:#}");
                        return None;
                    }
                };
                let mut metadata = Self::base_metadata(course, section, module, moodle_url);
                metadata.insert("page_url".into(), file_url.to_string());
                metadata.insert("file_name".into(), filename.to_string());
                metadata.insert("file_size".into(), bytes.len().to_string());
                Some(ConnectorDoc {
                    id: format!("moodle_page_{module_id}"),
                    semantic_identifier: format!("{course_name} / {section_name} / {module_name}"),
                    extension: file_ext(filename, ".html"),
                    size_bytes: bytes.len(),
                    blob: String::from_utf8_lossy(&bytes).to_string(),
                    source: DocumentSource::Moodle,
                    doc_updated_at: ts,
                    metadata,
                    raw_bytes: Some(bytes),
                })
            }
            "assign" | "quiz" => {
                let description = module
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if description.is_empty() {
                    return None;
                }
                let markdown = format!(
                    "# {module_name}\n\n**Type:** {}\n\n{}",
                    modname,
                    html_to_text(description)
                );
                let mut metadata = Self::base_metadata(course, section, module, moodle_url);
                metadata.insert("activity_type".into(), modname.to_string());
                metadata.insert("description".into(), description.to_string());
                Some(ConnectorDoc {
                    id: format!("moodle_{modname}_{module_id}"),
                    semantic_identifier: format!("{course_name} / {section_name} / {module_name}"),
                    extension: ".md".into(),
                    size_bytes: markdown.len(),
                    blob: markdown,
                    source: DocumentSource::Moodle,
                    doc_updated_at: ts,
                    metadata,
                    raw_bytes: None,
                })
            }
            "forum" => {
                let instance = module
                    .get("instance")
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                if instance.is_empty() {
                    return None;
                }
                let result = self
                    .call(
                        options,
                        "mod_forum_get_forum_discussions",
                        &[("forumid", instance.as_str())],
                    )
                    .await
                    .ok()?;
                let discussions = result
                    .get("discussions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if discussions.is_empty() {
                    return None;
                }
                let mut markdown = format!("# {module_name}\n");
                let mut latest = module
                    .get("timemodified")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                for discussion in &discussions {
                    let name = discussion
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let message = html_to_text(
                        discussion
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    );
                    markdown.push_str(&format!("\n## {name}\n\n{message}\n\n---\n"));
                    latest = latest.max(
                        discussion
                            .get("timemodified")
                            .and_then(Value::as_i64)
                            .unwrap_or(0),
                    );
                }
                let mut metadata = Self::base_metadata(course, section, module, moodle_url);
                metadata.insert("forum_id".into(), instance);
                metadata.insert("discussion_count".into(), discussions.len().to_string());
                Some(ConnectorDoc {
                    id: format!("moodle_forum_{module_id}"),
                    semantic_identifier: format!("{course_name} / {section_name} / {module_name}"),
                    extension: ".md".into(),
                    size_bytes: markdown.len(),
                    blob: markdown,
                    source: DocumentSource::Moodle,
                    doc_updated_at: mtime(Some(&Value::from(latest))),
                    metadata,
                    raw_bytes: None,
                })
            }
            "book" => {
                let chapters: Vec<Value> = contents
                    .iter()
                    .filter(|content| {
                        content
                            .get("filename")
                            .and_then(Value::as_str)
                            .map(|name| name.rsplit('/').next().unwrap_or(name) == "index.html")
                            .unwrap_or(false)
                            && content.get("fileurl").and_then(Value::as_str).is_some()
                    })
                    .cloned()
                    .collect();
                if chapters.is_empty() {
                    return None;
                }
                let mut markdown = format!("# {module_name}\n");
                let mut latest = module
                    .get("timemodified")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                for chapter in &chapters {
                    let url = chapter
                        .get("fileurl")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match self.download(options, url).await {
                        Ok(bytes) => {
                            markdown.push_str(&format!(
                                "\n{}\n\n---\n",
                                html_to_text(&String::from_utf8_lossy(&bytes))
                            ));
                            latest = latest.max(
                                chapter
                                    .get("timemodified")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0),
                            );
                        }
                        Err(error) => tracing::warn!("moodle: book chapter failed: {error:#}"),
                    }
                }
                let mut metadata = Self::base_metadata(course, section, module, moodle_url);
                metadata.insert("chapter_count".into(), chapters.len().to_string());
                Some(ConnectorDoc {
                    id: format!("moodle_book_{module_id}"),
                    semantic_identifier: format!("{course_name} / {section_name} / {module_name}"),
                    extension: ".md".into(),
                    size_bytes: markdown.len(),
                    blob: markdown,
                    source: DocumentSource::Moodle,
                    doc_updated_at: mtime(Some(&Value::from(latest))),
                    metadata,
                    raw_bytes: None,
                })
            }
            _ => None,
        }
    }

    async fn collect(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let moodle_url = self.moodle_url(options)?;
        let info = self
            .call(options, "core_webservice_get_site_info", &[])
            .await?;
        let userid = info
            .get("userid")
            .map(|v| v.to_string())
            .unwrap_or_default();
        let courses = self
            .call(
                options,
                "core_enrol_get_users_courses",
                &[("userid", userid.as_str())],
            )
            .await?;
        let mut docs = Vec::new();
        for course in courses.as_array().cloned().unwrap_or_default() {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            let course_id = course.get("id").map(|v| v.to_string()).unwrap_or_default();
            let sections = match self
                .call(
                    options,
                    "core_course_get_contents",
                    &[("courseid", course_id.as_str())],
                )
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!("moodle: course {course_id} contents failed: {error:#}");
                    continue;
                }
            };
            for section in sections.as_array().cloned().unwrap_or_default() {
                for module in section
                    .get("modules")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    if docs.len() >= options.max_items.max(1) {
                        break;
                    }
                    if let Some(doc) = self
                        .module_doc(options, &moodle_url, &course, &section, &module)
                        .await
                    {
                        docs.push(doc);
                    }
                }
            }
        }
        Ok(docs)
    }

    /// Validate the Moodle token via site info.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let value = self
            .call(options, "core_webservice_get_site_info", &[])
            .await?;
        if value.get("sitename").and_then(Value::as_str).is_none() {
            bail!("moodle: site info response is missing sitename");
        }
        Ok(())
    }

    /// List Moodle documents as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.collect(options).await? {
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "Moodle".into());
            files.push(crate::connectors::RemoteFile {
                id: doc.id,
                name: doc.semantic_identifier,
                path: format!(
                    "{}/{}",
                    metadata.get("course_name").cloned().unwrap_or_default(),
                    metadata.get("section_name").cloned().unwrap_or_default()
                ),
                extension: doc.extension,
                size_bytes: doc.size_bytes as u64,
                updated_at: doc.doc_updated_at.clone(),
                fingerprint: doc.doc_updated_at,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch Moodle documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.collect(options).await
    }
}


