//! External data source connectors — mirrors RAGFlow `common/data_source/`.
//!
//! Includes GitLab and GitHub connectors (token auth) plus the connector registry.
//! The connector fetches external content and converts it into connector
//! documents that can be synced into a knowledge base.

use std::collections::HashMap;

/// RAGFlow-aligned document source enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentSource {
    GitLab,
    /// GitHub repositories, issues and pull requests (RAGFlow `github` connector).
    GitHub,
    /// Bitbucket Cloud pull requests (RAGFlow `bitbucket` connector).
    Bitbucket,
    /// Dropbox files and folders (RAGFlow `dropbox_connector.py`).
    Dropbox,
    /// Seafile libraries and directories (RAGFlow `seafile_connector.py`).
    Seafile,
    /// Zendesk Help Center articles / Support tickets (RAGFlow `zendesk_connector.py`).
    Zendesk,
    /// Asana task attachments (RAGFlow `asana_connector.py`).
    Asana,
    /// OneDrive files via Microsoft Graph (RAGFlow `onedrive_connector.py`).
    OneDrive,
    /// SharePoint Online document libraries (RAGFlow `sharepoint_connector.py`).
    SharePoint,
    /// Outlook / Microsoft 365 mail (RAGFlow `outlook_connector.py`).
    Outlook,
    /// Slack channels and threads (RAGFlow `slack_connector.py`).
    Slack,
    /// Discord guild messages (RAGFlow `discord_connector.py`).
    Discord,
    /// Microsoft Teams channel conversations (RAGFlow `teams_connector.py`).
    Teams,
    /// Jira issues, comments and attachments (RAGFlow `jira/`).
    Jira,
    /// Moodle courses and modules (RAGFlow `moodle_connector.py`).
    Moodle,
    /// Salesforce CRM records (RAGFlow `salesforce_connector.py`).
    Salesforce,
    /// Generic REST API endpoints (RAGFlow `rest_api_connector.py`).
    RestApi,
    /// Google BigQuery rows (RAGFlow `bigquery_connector.py`).
    BigQuery,
    /// IMAP email messages and attachments (RAGFlow `imap_connector.py`).
    Imap,
    Blob,
    /// Local filesystem directory (RAGFlow has no local connector; this is the
    /// offline equivalent of the WebDAV/Blob file connectors).
    Local,
    /// WebDAV server (RAGFlow `DocumentSource.WEBDAV`).
    WebDav,
    /// Feishu / Lark cloud drive (飞书云空间).
    Feishu,
    /// Atlassian Confluence (RAGFlow `DocumentSource.CONFLUENCE`).
    Confluence,
    /// S3-protocol object storage (S3 / GCS-interop / Oracle S3-compat / MinIO;
    /// RAGFlow `DocumentSource.S3`).
    S3,
    /// 语雀 (Yuque) — China-friendly document repo (RAGFlow has no direct
    /// equivalent; local extension for mainland network parity).
    Yuque,
    /// 钉钉云盘 (DingTalk Drive) — mainland cloud disk via OpenAPI.
    DingTalk,
    /// RSS/Atom feed (RAGFlow `rss_connector.py` parity).
    Rss,
    /// Box cloud drive (RAGFlow `box_connector.py` parity).
    Box,
    /// Airtable base rows (RAGFlow `airtable_connector.py` parity).
    AirTable,
    /// Xquik X/Twitter post search (RAGFlow `xquik_connector.py` parity).
    Xquik,
    /// Sitemap-driven web crawler (RAGFlow `sitemap_connector.py` parity).
    Sitemap,
    /// Azure DevOps repositories and pull requests
    /// (RAGFlow `azure_devops/connector.py` parity).
    AzureDevOps,
}

impl DocumentSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            DocumentSource::GitLab => "gitlab",
            DocumentSource::GitHub => "github",
            DocumentSource::Bitbucket => "bitbucket",
            DocumentSource::Dropbox => "dropbox",
            DocumentSource::Seafile => "seafile",
            DocumentSource::Zendesk => "zendesk",
            DocumentSource::Asana => "asana",
            DocumentSource::OneDrive => "onedrive",
            DocumentSource::SharePoint => "sharepoint",
            DocumentSource::Outlook => "outlook",
            DocumentSource::Slack => "slack",
            DocumentSource::Discord => "discord",
            DocumentSource::Teams => "teams",
            DocumentSource::Jira => "jira",
            DocumentSource::Moodle => "moodle",
            DocumentSource::Salesforce => "salesforce",
            DocumentSource::RestApi => "rest_api",
            DocumentSource::BigQuery => "bigquery",
            DocumentSource::Imap => "imap",
            DocumentSource::Blob => "blob",
            DocumentSource::Local => "local",
            DocumentSource::WebDav => "webdav",
            DocumentSource::Feishu => "feishu",
            DocumentSource::Confluence => "confluence",
            DocumentSource::S3 => "s3",
            DocumentSource::Yuque => "yuque",
            DocumentSource::DingTalk => "dingtalk",
            DocumentSource::Rss => "rss",
            DocumentSource::Box => "box",
            DocumentSource::AirTable => "airtable",
            DocumentSource::Xquik => "xquik",
            DocumentSource::Sitemap => "sitemap",
            DocumentSource::AzureDevOps => "azure_devops",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "gitlab" => Some(DocumentSource::GitLab),
            "github" => Some(DocumentSource::GitHub),
            "bitbucket" => Some(DocumentSource::Bitbucket),
            "dropbox" => Some(DocumentSource::Dropbox),
            "seafile" => Some(DocumentSource::Seafile),
            "zendesk" => Some(DocumentSource::Zendesk),
            "asana" => Some(DocumentSource::Asana),
            "onedrive" => Some(DocumentSource::OneDrive),
            "sharepoint" => Some(DocumentSource::SharePoint),
            "outlook" => Some(DocumentSource::Outlook),
            "slack" => Some(DocumentSource::Slack),
            "discord" => Some(DocumentSource::Discord),
            "teams" => Some(DocumentSource::Teams),
            "jira" => Some(DocumentSource::Jira),
            "moodle" => Some(DocumentSource::Moodle),
            "salesforce" => Some(DocumentSource::Salesforce),
            "rest_api" => Some(DocumentSource::RestApi),
            "bigquery" => Some(DocumentSource::BigQuery),
            "imap" => Some(DocumentSource::Imap),
            "blob" => Some(DocumentSource::Blob),
            "local" => Some(DocumentSource::Local),
            "webdav" => Some(DocumentSource::WebDav),
            "feishu" => Some(DocumentSource::Feishu),
            "confluence" => Some(DocumentSource::Confluence),
            "s3" => Some(DocumentSource::S3),
            "yuque" => Some(DocumentSource::Yuque),
            "dingtalk" => Some(DocumentSource::DingTalk),
            "rss" => Some(DocumentSource::Rss),
            "box" => Some(DocumentSource::Box),
            "airtable" => Some(DocumentSource::AirTable),
            "xquik" => Some(DocumentSource::Xquik),
            "sitemap" => Some(DocumentSource::Sitemap),
            "azure_devops" => Some(DocumentSource::AzureDevOps),
            _ => None,
        }
    }
}

/// A connector-produced document (mirrors RAGFlow `Document` fields used by
/// connector runners: blob/semantic_identifier/extension/metadata).
#[derive(Debug, Clone)]
pub struct ConnectorDoc {
    pub id: String,
    /// Lossy UTF-8 preview/legacy text channel.
    pub blob: String,
    /// Exact upstream bytes for binary documents (PDF, Office, images).
    /// Ingestion writes this when present; connectors that only carry text
    /// leave it as None and the blob is written instead.
    pub raw_bytes: Option<Vec<u8>>,
    pub source: DocumentSource,
    pub semantic_identifier: String,
    pub extension: String,
    pub doc_updated_at: String,
    pub size_bytes: usize,
    pub metadata: HashMap<String, String>,
}

impl ConnectorDoc {
    /// Bytes to persist: exact upstream bytes for binary files, otherwise the
    /// lossy text channel used by API/document connectors.
    pub fn bytes(&self) -> &[u8] {
        self.raw_bytes
            .as_deref()
            .unwrap_or_else(|| self.blob.as_bytes())
    }

    /// Render a RAGFlow-style text blob (used for preview / ingestion).
    pub fn to_markdown(&self) -> String {
        format!("# {}\n\n{}", self.semantic_identifier, self.blob)
    }
}

/// Shared fetch options for connectors.
#[derive(Debug, Clone, Default)]
pub struct SourceOptions {
    /// Base URL of the source (e.g. https://gitlab.com).
    pub url: String,
    /// Auth token (e.g. GitLab personal access token).
    pub token: String,
    /// Optional project id / owner+repo.
    pub target: String,
    /// Whether to include issues and merge requests (gitlab).
    pub include_issues: bool,
    pub include_merge_requests: bool,
    /// Max files to fetch (safety bound).
    pub max_items: usize,
    /// Free-form credential / option key-values (RAGFlow `options` dict
    /// parity) — connectors with multi-field credentials (rdbms: host/port/
    /// user/password/database/connect_str/query/id_column/timestamp_column/
    /// content_columns) read from here.
    pub extra: std::collections::HashMap<String, String>,
}

pub mod gitlab;
pub use gitlab::GitLabConnector;

pub mod github;
pub use github::GitHubConnector;

pub mod bitbucket;
pub use bitbucket::BitbucketConnector;

pub mod dropbox;
pub use dropbox::DropboxConnector;

pub mod seafile;
pub use seafile::SeafileConnector;

pub mod zendesk;
pub use zendesk::ZendeskConnector;

pub mod asana;
pub use asana::AsanaConnector;

pub mod onedrive;
pub use onedrive::OneDriveConnector;

pub mod sharepoint;
pub use sharepoint::SharePointConnector;

pub mod outlook;
pub use outlook::OutlookConnector;

pub mod slack;
pub use slack::SlackConnector;

pub mod discord;
pub use discord::DiscordConnector;

pub mod teams;
pub use teams::TeamsConnector;

pub mod jira;
pub use jira::JiraConnector;

pub mod moodle;
pub use moodle::MoodleConnector;

pub mod salesforce;
pub use salesforce::SalesforceConnector;

pub mod rest_api;
pub use rest_api::RestApiConnector;

pub mod bigquery;
pub use bigquery::BigQueryConnector;

pub mod imap;
pub use imap::ImapConnector;

pub mod blob;
pub mod form_fields;
pub use blob::BlobConnector;
