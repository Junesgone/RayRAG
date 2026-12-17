//! IMAP email data source connector — mirrors RAGFlow `imap_connector.py`.
//!
//! Connects to an IMAP server (TLS by default, plaintext when explicitly
//! configured for testing), logs in, lists mailboxes, searches all UIDs, fetches
//! RFC822 messages, extracts headers/body/attachments and maps them to
//! documents.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal IMAP client.
pub struct ImapConnector {}

impl Default for ImapConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl ImapConnector {
    pub fn new() -> Self {
        Self {}
    }

    fn get_opt(options: &SourceOptions, key: &str) -> String {
        options
            .extra
            .get(key)
            .map(|value| value.trim().to_string())
            .unwrap_or_default()
    }

    fn host(options: &SourceOptions) -> Result<String> {
        let host = Self::get_opt(options, "config.imap_host");
        if host.is_empty() {
            bail!("imap: imap_host is required (config.imap_host)");
        }
        Ok(host)
    }

    fn port(options: &SourceOptions) -> u16 {
        Self::get_opt(options, "config.imap_port")
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .unwrap_or(993)
    }

    fn credentials(options: &SourceOptions) -> Result<(String, String)> {
        let username = Self::get_opt(options, "config.credentials.imap_username");
        let password = Self::get_opt(options, "config.credentials.imap_password");
        if username.is_empty() || password.is_empty() {
            bail!(
                "imap: username and password are required (config.credentials.imap_username / imap_password)"
            );
        }
        Ok((username, password))
    }

    fn tls_enabled(options: &SourceOptions) -> bool {
        Self::get_opt(options, "config.imap_tls") != "false"
    }

    fn max_messages(options: &SourceOptions) -> usize {
        options.max_items.max(1)
    }

    async fn open(&self, options: &SourceOptions) -> Result<Box<dyn AsyncStream>> {
        let host = Self::host(options)?;
        let port = Self::port(options);
        let stream = TcpStream::connect((host.as_str(), port))
            .await
            .with_context(|| format!("imap: connect {host}:{port} failed"))?;
        if !Self::tls_enabled(options) {
            return Ok(Box::new(stream));
        }
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = tokio_rustls::rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
        let server_name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|error| anyhow::anyhow!("imap: invalid server name {host}: {error}"))?;
        let tls = connector
            .connect(server_name, stream)
            .await
            .context("imap: TLS handshake failed")?;
        Ok(Box::new(tls))
    }

    async fn run_session(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let mut stream = self.open(options).await?;
        let mut sequence = 0u32;
        let mut next_tag = || {
            sequence += 1;
            format!("a{sequence}")
        };
        // Greeting.
        let greeting = read_line(&mut *stream).await?;
        if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
            bail!("imap: unexpected greeting: {greeting}");
        }
        let (username, password) = Self::credentials(options)?;
        let tag = next_tag();
        let response = command(
            &mut *stream,
            &tag,
            &format!("LOGIN \"{}\" \"{}\"", escape(&username), escape(&password)),
        )
        .await?;
        if !response.ok {
            bail!("imap: LOGIN failed: {}", response.detail());
        }
        let tag = next_tag();
        let list = command(&mut *stream, &tag, "LIST \"\" \"*\"").await?;
        let mut mailboxes = parse_mailboxes(&list.lines);
        if mailboxes.is_empty() {
            mailboxes.push("INBOX".to_string());
        }
        let mut docs: Vec<ConnectorDoc> = Vec::new();
        let limit = Self::max_messages(options);
        'mailboxes: for mailbox in mailboxes.into_iter().take(50) {
            if docs.len() >= limit {
                break;
            }
            let tag = next_tag();
            let select = command(
                &mut *stream,
                &tag,
                &format!("SELECT \"{}\"", escape(&mailbox)),
            )
            .await?;
            if !select.ok {
                continue;
            }
            let tag = next_tag();
            let search = command(&mut *stream, &tag, "UID SEARCH ALL").await?;
            let mut uids: Vec<String> = Vec::new();
            for line in &search.lines {
                if let Some(rest) = line.strip_prefix("* SEARCH") {
                    uids.extend(rest.split_whitespace().map(str::to_string));
                }
            }
            for uid in uids.into_iter().rev() {
                if docs.len() >= limit {
                    break 'mailboxes;
                }
                let tag = next_tag();
                let fetch = command(
                    &mut *stream,
                    &tag,
                    &format!("UID FETCH {uid} (BODY.PEEK[])"),
                )
                .await?;
                if !fetch.ok {
                    continue;
                }
                let Some(raw) = fetch.literals.first() else {
                    continue;
                };
                let parsed = parse_email(raw);
                let sender = parsed.from.clone();
                let email_id = if parsed.message_id.is_empty() {
                    let digest = hex::encode(Sha256::digest(raw));
                    format!("generated:{digest}")
                } else {
                    parsed.message_id.clone()
                };
                let subject = if parsed.subject.is_empty() {
                    "Unknown Subject".to_string()
                } else {
                    parsed.subject.clone()
                };
                let body_text = if !parsed.text.trim().is_empty() {
                    parsed.text.clone()
                } else if let Some(html) = &parsed.html {
                    html_to_text(html)
                } else {
                    String::new()
                };
                let mut email_metadata = HashMap::new();
                email_metadata.insert("folder".into(), mailbox.clone());
                email_metadata.insert("from".into(), sender.clone());
                email_metadata.insert("to".into(), parsed.to.clone());
                email_metadata.insert("cc".into(), parsed.cc.clone());
                docs.push(ConnectorDoc {
                    id: email_id.clone(),
                    size_bytes: body_text.len(),
                    blob: body_text,
                    source: DocumentSource::Imap,
                    semantic_identifier: subject.clone(),
                    extension: ".txt".into(),
                    doc_updated_at: parsed.date.clone(),
                    metadata: email_metadata,
                    raw_bytes: None,
                });
                for (filename, content_type, bytes) in parsed.attachments {
                    if docs.len() >= limit {
                        break;
                    }
                    if bytes.len() > 20 * 1024 * 1024 {
                        continue;
                    }
                    let extension = match filename.rsplit_once('.') {
                        Some((_, ext)) => format!(".{ext}"),
                        None => String::new(),
                    };
                    let mut metadata = HashMap::new();
                    metadata.insert("parent_email_id".into(), email_id.clone());
                    metadata.insert("parent_subject".into(), subject.clone());
                    metadata.insert("attachment_filename".into(), filename.clone());
                    metadata.insert("attachment_content_type".into(), content_type);
                    docs.push(ConnectorDoc {
                        id: format!("{email_id}#att:{filename}"),
                        size_bytes: bytes.len(),
                        blob: String::from_utf8_lossy(&bytes).to_string(),
                        source: DocumentSource::Imap,
                        semantic_identifier: filename,
                        extension,
                        doc_updated_at: parsed.date.clone(),
                        metadata,
                        raw_bytes: Some(bytes),
                    });
                }
            }
        }
        let tag = next_tag();
        let _ = command(&mut *stream, &tag, "LOGOUT").await;
        Ok(docs)
    }

    /// Validate the connection and credentials via LIST.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let mut stream = self.open(options).await?;
        let greeting = read_line(&mut *stream).await?;
        if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
            bail!("imap: unexpected greeting: {greeting}");
        }
        let (username, password) = Self::credentials(options)?;
        let login = command(
            &mut *stream,
            "a1",
            &format!("LOGIN \"{}\" \"{}\"", escape(&username), escape(&password)),
        )
        .await?;
        if !login.ok {
            bail!("imap: LOGIN failed: {}", login.detail());
        }
        let list = command(&mut *stream, "a2", "LIST \"\" \"*\"").await?;
        if !list.ok {
            bail!("imap: LIST failed: {}", list.detail());
        }
        let _ = command(&mut *stream, "a3", "LOGOUT").await;
        Ok(())
    }

    /// List messages and attachments as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.run_session(options).await? {
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "Imap".into());
            files.push(crate::connectors::RemoteFile {
                id: doc.id,
                name: doc.semantic_identifier,
                path: metadata.get("folder").cloned().unwrap_or_default(),
                extension: doc.extension,
                size_bytes: doc.size_bytes as u64,
                updated_at: doc.doc_updated_at.clone(),
                fingerprint: doc.doc_updated_at,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch messages and attachments as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.run_session(options).await
    }
}

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[derive(Default)]
struct ImapResponse {
    lines: Vec<String>,
    literals: Vec<Vec<u8>>,
    ok: bool,
    detail: String,
}

impl ImapResponse {
    fn detail(&self) -> String {
        if !self.detail.is_empty() {
            return self.detail.clone();
        }
        self.lines.join(" | ")
    }
}

async fn read_byte<S: AsyncRead + Unpin + ?Sized>(stream: &mut S) -> Result<Option<u8>> {
    let mut byte = [0u8; 1];
    match stream.read(&mut byte).await? {
        0 => Ok(None),
        _ => Ok(Some(byte[0])),
    }
}

async fn read_line<S: AsyncRead + Unpin + ?Sized>(stream: &mut S) -> Result<String> {
    let mut bytes = Vec::new();
    loop {
        match read_byte(stream).await? {
            None => break,
            Some(b'\n') => break,
            Some(byte) => bytes.push(byte),
        }
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

async fn read_exact<S: AsyncRead + Unpin + ?Sized>(stream: &mut S, size: usize) -> Result<Vec<u8>> {
    let mut buffer = vec![0u8; size];
    stream
        .read_exact(&mut buffer)
        .await
        .context("imap: short literal read")?;
    Ok(buffer)
}

async fn command<S: AsyncRead + AsyncWrite + Unpin + ?Sized>(
    stream: &mut S,
    tag: &str,
    line: &str,
) -> Result<ImapResponse> {
    stream
        .write_all(format!("{tag} {line}\r\n").as_bytes())
        .await?;
    stream.flush().await?;
    let mut response = ImapResponse::default();
    loop {
        let line = read_line(stream).await?;
        if let Some(rest) = line.strip_prefix(&format!("{tag} ")) {
            response.ok = rest.starts_with("OK");
            response.detail = rest.to_string();
            break;
        }
        response.lines.push(line.clone());
        if line.ends_with('}') {
            if let Some(open) = line.rfind('{') {
                let size = line[open + 1..line.len() - 1].parse::<usize>().ok();
                if let Some(size) = size {
                    let literal = read_exact(stream, size).await?;
                    let _ = read_exact(stream, 2).await;
                    response.literals.push(literal);
                }
            }
        }
    }
    Ok(response)
}

fn parse_mailboxes(lines: &[String]) -> Vec<String> {
    let mut mailboxes = Vec::new();
    for line in lines {
        let Some(rest) = line.strip_prefix("* LIST ") else {
            continue;
        };
        if rest.starts_with('(') {
            if let Some(close) = rest.find(')') {
                let attributes = &rest[1..close];
                if attributes.to_ascii_lowercase().contains("\\noselect") {
                    continue;
                }
            }
        }
        // Mailbox name is the last quoted token (or the final bare token).
        let name = if let Some(last_quote) = rest.rfind('"') {
            let before = &rest[..last_quote];
            if let Some(open) = before.rfind('"') {
                rest[open + 1..last_quote].to_string()
            } else {
                rest.trim().trim_matches('"').to_string()
            }
        } else {
            rest.split_whitespace()
                .last()
                .unwrap_or_default()
                .to_string()
        };
        if !name.is_empty() {
            mailboxes.push(name);
        }
    }
    mailboxes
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
    let decoded = text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_encoded_words(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find("=?") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some((charset, after_charset)) = after.split_once('?') else {
            out.push_str("=?");
            rest = after;
            continue;
        };
        let Some((encoding, after_encoding)) = after_charset.split_once('?') else {
            out.push_str("=?");
            rest = after;
            continue;
        };
        let Some((data, after_data)) = after_encoding.split_once("?=") else {
            out.push_str("=?");
            rest = after;
            continue;
        };
        let _ = charset;
        let decoded = match encoding.to_ascii_uppercase().as_str() {
            "B" => base64::engine::general_purpose::STANDARD
                .decode(data.as_bytes())
                .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                .unwrap_or_else(|_| data.to_string()),
            "Q" => {
                let replaced = data.replace('_', " ");
                let mut bytes = Vec::new();
                let mut chars = replaced.bytes();
                while let Some(byte) = chars.next() {
                    if byte == b'=' {
                        let high = chars.next();
                        let low = chars.next();
                        if let (Some(high), Some(low)) = (high, low) {
                            if let Ok(value) =
                                u8::from_str_radix(&format!("{}{}", high as char, low as char), 16)
                            {
                                bytes.push(value);
                                continue;
                            }
                        }
                        bytes.push(b'=');
                    } else {
                        bytes.push(byte);
                    }
                }
                String::from_utf8_lossy(&bytes).to_string()
            }
            _ => data.to_string(),
        };
        out.push_str(&decoded);
        rest = after_data;
    }
    out.push_str(rest);
    out
}

fn parse_headers(raw: &[u8]) -> (Vec<(String, String)>, usize) {
    let mut end = raw.len();
    for window in raw.windows(4) {
        if window == b"\r\n\r\n" {
            end = window.as_ptr() as usize - raw.as_ptr() as usize;
            break;
        }
    }
    let header_bytes = &raw[..end];
    let body_start = if end + 4 <= raw.len() {
        end + 4
    } else {
        raw.len()
    };
    let text = String::from_utf8_lossy(header_bytes);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = headers.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    (headers, body_start)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn decode_body(bytes: &[u8], encoding: &str) -> Vec<u8> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let compact: String = String::from_utf8_lossy(bytes)
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            base64::engine::general_purpose::STANDARD
                .decode(compact.as_bytes())
                .unwrap_or_else(|_| bytes.to_vec())
        }
        "quoted-printable" => {
            let mut out = Vec::new();
            let mut chars = bytes.iter().copied().peekable();
            while let Some(byte) = chars.next() {
                if byte == b'=' {
                    if chars.peek() == Some(&b'\n') {
                        chars.next();
                        continue;
                    }
                    if chars.peek() == Some(&b'\r') {
                        chars.next();
                        if chars.peek() == Some(&b'\n') {
                            chars.next();
                        }
                        continue;
                    }
                    let high = chars.next();
                    let low = chars.next();
                    if let (Some(high), Some(low)) = (high, low) {
                        if let Ok(value) =
                            u8::from_str_radix(&format!("{}{}", high as char, low as char), 16)
                        {
                            out.push(value);
                            continue;
                        }
                    }
                    out.push(b'=');
                } else {
                    out.push(byte);
                }
            }
            out
        }
        _ => bytes.to_vec(),
    }
}

fn header_param(value: &str, key: &str) -> Option<String> {
    for part in value.split(';').skip(1) {
        let part = part.trim();
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(key) {
            return Some(value.trim().trim_matches('"').to_string());
        }
    }
    None
}

fn split_multipart(body: &[u8], boundary: &str) -> Vec<Vec<u8>> {
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();
    let mut parts = Vec::new();
    let mut positions = Vec::new();
    let mut index = 0;
    while index + marker_bytes.len() <= body.len() {
        if &body[index..index + marker_bytes.len()] == marker_bytes {
            positions.push(index);
            index += marker_bytes.len();
        } else {
            index += 1;
        }
    }
    for (position_index, start) in positions.iter().enumerate() {
        let mut part_start = start + marker_bytes.len();
        if body.get(part_start..part_start + 2) == Some(b"--") {
            break;
        }
        if body.get(part_start..part_start + 2) == Some(b"\r\n") {
            part_start += 2;
        } else if body.get(part_start..part_start + 1) == Some(b"\n") {
            part_start += 1;
        }
        let part_end = positions
            .get(position_index + 1)
            .copied()
            .unwrap_or(body.len());
        let mut slice = &body[part_start.min(part_end)..part_end];
        while slice.ends_with(b"\r\n") || slice.ends_with(b"\n") {
            slice = &slice[..slice.len() - 1];
        }
        parts.push(slice.to_vec());
    }
    parts
}

#[derive(Default)]
struct ParsedEmail {
    subject: String,
    from: String,
    to: String,
    cc: String,
    date: String,
    message_id: String,
    text: String,
    html: Option<String>,
    attachments: Vec<(String, String, Vec<u8>)>,
}

fn walk_mime(raw: &[u8], parsed: &mut ParsedEmail) {
    let (headers, body_start) = parse_headers(raw);
    let body = &raw[body_start.min(raw.len())..];
    let content_type = header(&headers, "content-type")
        .unwrap_or("text/plain")
        .to_string();
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or("text/plain")
        .trim()
        .to_ascii_lowercase();
    if media_type.starts_with("multipart/") {
        if let Some(boundary) = header_param(&content_type, "boundary") {
            for part in split_multipart(body, &boundary) {
                walk_mime(&part, parsed);
            }
        }
        return;
    }
    let encoding = header(&headers, "content-transfer-encoding").unwrap_or("7bit");
    let decoded = decode_body(body, encoding);
    let disposition = header(&headers, "content-disposition").unwrap_or_default();
    let filename =
        header_param(&content_type, "name").or_else(|| header_param(disposition, "filename"));
    if disposition.to_ascii_lowercase().starts_with("attachment")
        || (disposition.to_ascii_lowercase().starts_with("inline") && filename.is_some())
    {
        parsed.attachments.push((
            filename.unwrap_or_else(|| "attachment.bin".into()),
            media_type,
            decoded,
        ));
        return;
    }
    if media_type == "text/html" {
        if parsed.html.is_none() {
            parsed.html = Some(String::from_utf8_lossy(&decoded).to_string());
        }
    } else if media_type == "text/plain" && parsed.text.trim().is_empty() {
        parsed.text = String::from_utf8_lossy(&decoded).to_string();
    }
}

fn parse_email(raw: &[u8]) -> ParsedEmail {
    let mut parsed = ParsedEmail::default();
    let (headers, _) = parse_headers(raw);
    let get = |name: &str| {
        header(&headers, name)
            .map(decode_encoded_words)
            .unwrap_or_default()
    };
    parsed.subject = get("subject");
    parsed.from = get("from");
    parsed.to = {
        let to = get("to");
        if to.is_empty() {
            get("delivered-to")
        } else {
            to
        }
    };
    parsed.cc = get("cc");
    parsed.message_id = get("message-id");
    let date_header = get("date");
    parsed.date = chrono::DateTime::parse_from_rfc2822(date_header.trim())
        .map(|date| date.with_timezone(&chrono::Utc).to_rfc3339())
        .unwrap_or_default();
    walk_mime(raw, &mut parsed);
    parsed
}


