//! Specialized app parsers — domain-specific document extraction.
//! Mirrors RAGFlow's `rag/app/` (audio/book/email/laws/manual/paper/picture/qa/
//! table/tag/presentation/resume). Each parser delegates to the rich
//! pure-algorithm ports in `crate::{book,laws,qa,tag,table,presentation,resume}`
//! when the input is in a text/structured format and falls back to section
//! organization over already-extracted PDF/Office text otherwise.

use crate::parser::{Parse, new_document};
use crate::{Document, Result};
use regex::Regex;

/// Route a `chunk_method` (RAGFlow `parser_id`) to its domain parser —
/// mirrors `rag/app/app_parsers.py get_parser`. Returns `None` for the
/// generic methods (`naive`/`token`/`title`/`manual`/`one`/`knowledge_graph`)
/// and unknown values so the MIME-based pipeline keeps handling them.
pub fn parser_for_method(method: &str) -> Option<Box<dyn Parse>> {
    match method.to_ascii_lowercase().as_str() {
        "email" => Some(Box::new(EmailParser::new())),
        "paper" => Some(Box::new(PaperParser::new())),
        "laws" => Some(Box::new(LawsParser::new())),
        "book" => Some(Box::new(BookParser::new())),
        "picture" => Some(Box::new(PictureParser::new())),
        "table" => Some(Box::new(TableParser::new())),
        "tag" => Some(Box::new(TagParser::new())),
        "presentation" => Some(Box::new(PresentationParser::new())),
        "audio" => Some(Box::new(AudioParser::new())),
        "qa" => Some(Box::new(QaParser::new())),
        "resume" => Some(Box::new(ResumeParser::new())),
        _ => None,
    }
}

// ── Email (RFC822/MIME: headers, HTML body, attachments) ───────────

#[derive(Default)]
pub struct EmailParser;
impl EmailParser {
    pub fn new() -> Self {
        Self
    }

    fn decode_payload(payload: &[u8], encoding: &str) -> Vec<u8> {
        match encoding.trim().to_ascii_lowercase().as_str() {
            "base64" => {
                use base64::Engine;
                let cleaned: String = payload
                    .iter()
                    .filter(|b| !b.is_ascii_whitespace())
                    .map(|b| *b as char)
                    .collect();
                base64::engine::general_purpose::STANDARD
                    .decode(cleaned.as_bytes())
                    .unwrap_or_else(|_| payload.to_vec())
            }
            "quoted-printable" => {
                let mut out = Vec::with_capacity(payload.len());
                let mut i = 0;
                while i < payload.len() {
                    if payload[i] == b'=' {
                        if i + 2 < payload.len() && payload[i + 1] == b'\r' && payload[i + 2] == b'\n' {
                            i += 3;
                            continue;
                        }
                        if i + 1 < payload.len() && payload[i + 1] == b'\n' {
                            i += 2;
                            continue;
                        }
                        if i + 2 < payload.len()
                            && let Ok(hex) = std::str::from_utf8(&payload[i + 1..i + 3])
                            && let Ok(byte) = u8::from_str_radix(hex, 16)
                        {
                            out.push(byte);
                            i += 3;
                            continue;
                        }
                    }
                    out.push(payload[i]);
                    i += 1;
                }
                out
            }
            _ => payload.to_vec(),
        }
    }

    fn decode_text(payload: &[u8]) -> String {
        match String::from_utf8(payload.to_vec()) {
            Ok(text) => text,
            Err(_) => {
                let (decoded, _, _) = encoding_rs::GBK.decode(payload);
                let text = decoded.into_owned();
                if text.is_empty() {
                    String::from_utf8_lossy(payload).into_owned()
                } else {
                    text
                }
            }
        }
    }

    fn split_headers_body(raw: &str) -> (&str, &str) {
        if let Some(index) = raw.find("\r\n\r\n") {
            (&raw[..index], &raw[index + 4..])
        } else if let Some(index) = raw.find("\n\n") {
            (&raw[..index], &raw[index + 2..])
        } else {
            (raw, "")
        }
    }

    fn parse_headers(header_block: &str) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = Vec::new();
        for line in header_block.lines() {
            if line.starts_with(' ') || line.starts_with('\t') {
                if let Some(last) = headers.last_mut() {
                    last.1.push(' ');
                    last.1.push_str(line.trim());
                }
                continue;
            }
            if let Some((key, value)) = line.split_once(':') {
                headers.push((key.trim().to_string(), value.trim().to_string()));
            }
        }
        headers
    }

    fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn boundary(content_type: &str) -> Option<String> {
        let marker = content_type.to_ascii_lowercase().find("boundary=")?;
        let rest = &content_type[marker + "boundary=".len()..];
        let value = rest.trim_start().trim_start_matches('"');
        let end = if rest.trim_start().starts_with('"') {
            value.find('"').unwrap_or(value.len())
        } else {
            value
                .find(|c: char| c == ';' || c.is_whitespace())
                .unwrap_or(value.len())
        };
        Some(value[..end].trim().to_string())
    }

    fn filename_from(part_headers: &[(String, String)], content_type: &str) -> Option<String> {
        if let Some(disposition) = Self::header_value(part_headers, "Content-Disposition") {
            if let Some(index) = disposition.find("filename=") {
                let rest = &disposition[index + "filename=".len()..];
                let trimmed = rest.trim_start().trim_start_matches('"');
                let end = if rest.trim_start().starts_with('"') {
                    trimmed.find('"').unwrap_or(trimmed.len())
                } else {
                    trimmed
                        .find(|c: char| c == ';' || c.is_whitespace())
                        .unwrap_or(trimmed.len())
                };
                let name = trimmed[..end].trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
        if let Some(index) = content_type.find("name=") {
            let rest = &content_type[index + "name=".len()..];
            let trimmed = rest.trim_start().trim_start_matches('"');
            let end = if rest.trim_start().starts_with('"') {
                trimmed.find('"').unwrap_or(trimmed.len())
            } else {
                trimmed
                    .find(|c: char| c == ';' || c.is_whitespace())
                    .unwrap_or(trimmed.len())
            };
            let name = trimmed[..end].trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
        None
    }

    fn collect_parts(
        headers: &[(String, String)],
        body: &str,
        text_parts: &mut Vec<String>,
        html_parts: &mut Vec<String>,
        attachments: &mut Vec<(String, String)>,
    ) {
        let content_type = Self::header_value(headers, "Content-Type").unwrap_or("text/plain");
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or("text/plain")
            .trim()
            .to_ascii_lowercase();
        if mime.starts_with("multipart/") {
            if let Some(boundary) = Self::boundary(content_type) {
                let delimiter = format!("--{boundary}");
                for chunk in body.split(&delimiter).skip(1) {
                    let chunk = chunk.trim_start_matches(['\r', '\n']);
                    if chunk.starts_with("--") {
                        break;
                    }
                    let (part_header_block, part_body) = Self::split_headers_body(chunk);
                    let part_headers = Self::parse_headers(part_header_block);
                    let part_body = part_body.trim_end_matches(|c| c == '\r' || c == '\n');
                    Self::collect_parts(
                        &part_headers,
                        part_body,
                        text_parts,
                        html_parts,
                        attachments,
                    );
                }
            }
            return;
        }
        let encoding = Self::header_value(headers, "Content-Transfer-Encoding").unwrap_or("");
        let decoded = Self::decode_payload(body.as_bytes(), encoding);
        let filename = Self::filename_from(headers, content_type);
        let is_attachment = Self::header_value(headers, "Content-Disposition")
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("attachment"))
            || filename.is_some();
        if is_attachment && mime != "text/plain" && !mime.starts_with("multipart/") {
            let name = filename.unwrap_or_else(|| format!("attachment.{}", mime.split('/').last().unwrap_or("bin")));
            let text = Self::decode_text(&decoded);
            let attachment_text = if mime.starts_with("text/") || mime == "application/json" || mime == "message/rfc822" {
                if mime == "text/html" {
                    crate::parser::html::HtmlParser::strip_tags(&text)
                } else {
                    text
                }
            } else {
                format!("[binary attachment: {mime}, {} bytes]", decoded.len())
            };
            attachments.push((name, attachment_text));
            return;
        }
        if mime == "text/html" {
            html_parts.push(Self::decode_text(&decoded));
        } else if mime == "text/plain" {
            text_parts.push(Self::decode_text(&decoded));
        } else if let Some(name) = filename {
            attachments.push((name, Self::decode_text(&decoded)));
        }
    }

    fn extract(&self, data: &[u8]) -> Result<String> {
        let raw = String::from_utf8_lossy(data).into_owned();
        let (header_block, body) = Self::split_headers_body(&raw);
        let headers = Self::parse_headers(header_block);
        let mut text_parts: Vec<String> = Vec::new();
        let mut html_parts: Vec<String> = Vec::new();
        let mut attachments: Vec<(String, String)> = Vec::new();
        Self::collect_parts(&headers, body, &mut text_parts, &mut html_parts, &mut attachments);
        let mut text = String::from("<!--EMAIL_START-->\n");
        for (key, value) in &headers {
            text.push_str(&format!("{}: {}\n", key, value));
        }
        for part in &text_parts {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                text.push_str(trimmed);
                text.push('\n');
            }
        }
        for html in &html_parts {
            let stripped = crate::parser::html::HtmlParser::strip_tags(html);
            let trimmed = stripped.trim();
            if !trimmed.is_empty() {
                text.push_str(trimmed);
                text.push('\n');
            }
        }
        if !attachments.is_empty() {
            text.push_str("<!--EMAIL_ATTACHMENTS-->\n");
            for (name, content) in &attachments {
                text.push_str(&format!("<!--ATTACHMENT: {name}-->\n"));
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    text.push_str(trimmed);
                    text.push('\n');
                }
            }
        }
        text.push_str("<!--EMAIL_END-->\n");
        Ok(text)
    }
}
impl Parse for EmailParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(data)?,
            "message/rfc822",
            data.len(),
        ))
    }
}

// ── Academic Paper Parser ──────────────────────────────────────

#[derive(Default)]
pub struct PaperParser;
impl PaperParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, data: &[u8]) -> Result<String> {
        let content = String::from_utf8_lossy(data);
        let mut text = String::from("<!--PAPER_START-->\n");
        let sections = Regex::new(
            r"(?im)^(?:Abstract|Introduction|Related Work|Method|Experiment|Result|Conclusion|Reference|Discussion|Background|Approach|Evaluation|摘要|引言|绪论|方法|实验|结论|参考文献|讨论)\b",
        )?;
        let parts: Vec<&str> = sections.split(&content).collect();
        let headers: Vec<&str> = sections.find_iter(&content).map(|m| m.as_str()).collect();
        let mut blocks: Vec<(&str, &str)> = Vec::new();
        if let Some(first) = parts.first().filter(|part| !part.trim().is_empty()) {
            blocks.push(("Title/Abstract", first.trim()));
        }
        for (index, header) in headers.iter().enumerate() {
            if let Some(part) = parts.get(index + 1) {
                blocks.push((header.trim(), part.trim()));
            }
        }
        let grouped = if blocks.is_empty() {
            Vec::new()
        } else {
            let section_pairs: Vec<(String, String)> = blocks
                .iter()
                .flat_map(|(title, body)| {
                    let mut pairs: Vec<(String, String)> = vec![(title.to_string(), "title".to_string())];
                    if !body.is_empty() {
                        pairs.push((body.to_string(), "text".to_string()));
                    }
                    pairs
                })
                .collect::<Vec<_>>();
            let refs: Vec<crate::paper::Section> = section_pairs
                .iter()
                .map(|(text, layout)| (text.as_str(), layout.as_str()))
                .collect();
            crate::paper::group_sections(&refs)
        };
        if grouped.is_empty() {
            for (i, part) in parts.iter().enumerate() {
                if i == 0 && !part.trim().is_empty() {
                    text.push_str(&format!("# Title/Abstract\n{}\n\n", part.trim()));
                } else if i > 0 && i <= headers.len() {
                    text.push_str(&format!("## {}\n{}\n\n", headers[i - 1], part.trim()));
                }
            }
        } else {
            for section in grouped {
                text.push_str(&section);
                text.push_str("\n\n");
            }
        }
        text.push_str("<!--PAPER_END-->\n");
        Ok(text)
    }
}
impl Parse for PaperParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(data)?,
            "application/pdf",
            data.len(),
        ))
    }
}

// ── Legal Document Parser ──────────────────────────────────────

#[derive(Default)]
pub struct LawsParser;
impl LawsParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, name: &str, data: &[u8]) -> Result<String> {
        let content = String::from_utf8_lossy(data);
        let mut text = String::from("<!--LAWS_START-->\n");
        let lower = name.to_ascii_lowercase();
        let text_like = lower.ends_with(".txt")
            || lower.ends_with(".md")
            || lower.ends_with(".markdown")
            || lower.ends_with(".mdx");
        let parsed = if text_like {
            crate::laws::parse_laws_text(name, &content, 3)
        } else {
            Err("binary-extracted content".to_string())
        };
        match parsed {
            Ok(chunks) if !chunks.is_empty() => {
                for chunk in chunks {
                    text.push_str(chunk.trim());
                    text.push_str("\n\n");
                }
            }
            Ok(_) => {
                tracing::debug!(
                    document = %name,
                    "laws parser produced no chunks; falling back to article-heading sections"
                );
                self.fallback_sections(&content, &mut text)?;
            }
            Err(error) => {
                if text_like {
                    tracing::warn!(
                        document = %name,
                        %error,
                        "laws parser failed; falling back to article-heading sections"
                    );
                }
                self.fallback_sections(&content, &mut text)?;
            }
        }
        text.push_str("<!--LAWS_END-->\n");
        Ok(text)
    }

    fn fallback_sections(&self, content: &str, text: &mut String) -> Result<()> {
                let article_re =
                    Regex::new(r"(?im)^(?:Article|第[一二三四五六七八九十百千]+条|Section)\s*\d*")?;
                let parts: Vec<&str> = article_re.split(&content).collect();
                let headers: Vec<&str> =
                    article_re.find_iter(&content).map(|m| m.as_str()).collect();
                for (i, part) in parts.iter().enumerate() {
                    if i == 0 && !part.trim().is_empty() {
                        text.push_str(&format!("{}\n\n", part.trim()));
                    } else if i > 0 && i <= headers.len() {
                        text.push_str(&format!("## {}\n{}\n\n", headers[i - 1], part.trim()));
                    }
                }
        Ok(())
    }
}
impl Parse for LawsParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(name, data)?,
            "application/pdf",
            data.len(),
        ))
    }
}

// ── Book Parser ────────────────────────────────────────────────

#[derive(Default)]
pub struct BookParser;
impl BookParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, name: &str, data: &[u8]) -> Result<String> {
        let content = String::from_utf8_lossy(data);
        let mut text = String::from("<!--BOOK_START-->\n");
        if name.to_ascii_lowercase().ends_with(".txt") {
            match crate::book::parse_book_text(name, &content, 512) {
                Ok(chunks) if !chunks.is_empty() => {
                    for chunk in chunks {
                        text.push_str(chunk.trim());
                        text.push_str("\n\n");
                    }
                    text.push_str("<!--BOOK_END-->\n");
                    return Ok(text);
                }
                Ok(_) => tracing::debug!(
                    document = %name,
                    "book parser produced no chunks; falling back to chapter-heading sections"
                ),
                Err(error) => tracing::warn!(
                    document = %name,
                    %error,
                    "book parser failed; falling back to chapter-heading sections"
                ),
            }
        }
        let ch_re = Regex::new(
            r"(?im)^(?:Chapter|CHAPTER|Part|PART|第[一二三四五六七八九十百千]+章|第[零一二三四五六七八九十百0-9]+部分)\s*\d*.*$",
        )?;
        let parts: Vec<&str> = ch_re.split(&content).collect();
        let headers: Vec<&str> = ch_re.find_iter(&content).map(|m| m.as_str()).collect();
        for (i, part) in parts.iter().enumerate() {
            if i == 0 && !part.trim().is_empty() {
                text.push_str(&format!("{}\n\n", part.trim()));
            } else if i > 0 && i <= headers.len() {
                text.push_str(&format!("## {}\n{}\n\n", headers[i - 1], part.trim()));
            }
        }
        text.push_str("<!--BOOK_END-->\n");
        Ok(text)
    }
}
impl Parse for BookParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(name, data)?,
            "application/pdf",
            data.len(),
        ))
    }
}

// ── Picture / Image Content Parser ─────────────────────────────

#[derive(Default)]
pub struct PictureParser {
    figure: crate::parser::figure::FigureParser,
}
impl PictureParser {
    pub fn new() -> Self {
        Self {
            figure: crate::parser::figure::FigureParser::new(),
        }
    }
}
impl Parse for PictureParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        self.figure.parse(name, data)
    }
}

// ── Table-specific Parser ──────────────────────────────────────

#[derive(Default)]
pub struct TableParser;
impl TableParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, data: &[u8]) -> Result<String> {
        let content = String::from_utf8_lossy(data);
        let text = format!("<!--TABLE_START-->\n{}\n<!--TABLE_END-->\n", content.trim());
        Ok(text)
    }
}
impl Parse for TableParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(data)?,
            "text/csv",
            data.len(),
        ))
    }
}

// ── Tag / Metadata Generator ───────────────────────────────────

#[derive(Default)]
pub struct TagParser;
impl TagParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, name: &str, data: &[u8]) -> Result<String> {
        let content = String::from_utf8_lossy(data);
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".txt") || lower.ends_with(".csv") {
            match crate::tag::parse_tag_file(name, &content) {
                Ok(pairs) if !pairs.is_empty() => {
                    let mut text = String::from("<!--TAG_START-->\n");
                    for pair in pairs {
                        text.push_str(&format!("{}\t{}\n", pair.content, pair.tags.join(",")));
                    }
                    text.push_str("<!--TAG_END-->\n");
                    return Ok(text);
                }
                Ok(_) => tracing::debug!(
                    document = %name,
                    "tag parser produced no pairs; falling back to keyword tags"
                ),
                Err(error) => tracing::warn!(
                    document = %name,
                    %error,
                    "tag parser failed; falling back to keyword tags"
                ),
            }
        }
        let lower_content = content.to_lowercase();
        let mut tags = Vec::new();
        let keywords = [
            ("api", "API"),
            ("rust", "Rust"),
            ("python", "Python"),
            ("database", "Database"),
            ("machine learning", "ML"),
            ("ai", "AI"),
            ("deep learning", "Deep Learning"),
            ("web", "Web"),
            ("mobile", "Mobile"),
            ("security", "Security"),
            ("cloud", "Cloud"),
            ("devops", "DevOps"),
            ("testing", "Testing"),
            ("frontend", "Frontend"),
            ("backend", "Backend"),
            ("algorithm", "Algorithm"),
        ];
        for (kw, tag) in &keywords {
            if lower_content.contains(kw) {
                tags.push(*tag);
            }
        }
        Ok(format!(
            "<!--TAG_START-->\n{}\n<!--TAG_END-->\n",
            tags.join(", ")
        ))
    }
}
impl Parse for TagParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(name, data)?,
            "text/plain",
            data.len(),
        ))
    }
}

// ── Presentation (non-PPTX) Parser ─────────────────────────────

#[derive(Default)]
pub struct PresentationParser;
impl PresentationParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, data: &[u8]) -> Result<String> {
        let content = String::from_utf8_lossy(data);
        let mut text = String::from("<!--PRESENTATION_START-->\n");
        // Preserve the PPT parser's `<!-- Slide N -->` markers so the
        // PresentationChunker can emit one chunk per slide.
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            text.push_str(trimmed);
            text.push('\n');
        }
        text.push_str("<!--PRESENTATION_END-->\n");
        Ok(text)
    }
}
impl Parse for PresentationParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(data)?,
            "text/plain",
            data.len(),
        ))
    }
}

// ── Audio Parser (metadata) ───────────────────────────────────

#[derive(Default)]
pub struct AudioParser;
impl AudioParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, name: &str, data: &[u8]) -> Result<String> {
        let basename = std::path::Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("audio");
        let duration = format!("[{:.1}s]", data.len() as f64 / 16000.0);
        Ok(format!(
            "<!--AUDIO_START-->\n[Audio: {}] {}\n<!--AUDIO_END-->\n",
            basename, duration
        ))
    }
}
impl Parse for AudioParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(name, data)?,
            "audio/mpeg",
            data.len(),
        ))
    }
}

// ── Q&A / Interview Parser ────────────────────────────────────

#[derive(Default)]
pub struct QaParser;
impl QaParser {
    pub fn new() -> Self {
        Self
    }
    fn extract(&self, name: &str, data: &[u8]) -> Result<String> {
        let content = String::from_utf8_lossy(data);
        let lower = name.to_ascii_lowercase();
        let text_like = lower.ends_with(".txt")
            || lower.ends_with(".csv")
            || lower.ends_with(".md")
            || lower.ends_with(".markdown")
            || lower.ends_with(".mdx");
        if text_like {
            match crate::qa::parse_qa_file(name, &content) {
                Ok(pairs) if !pairs.is_empty() => {
                    let mut text = String::from("<!--QA_START-->\n");
                    for (content, _ltks, row_num) in pairs {
                        text.push_str(&format!("{}\n<!--QA_ROW: {row_num}-->\n", content.trim()));
                    }
                    text.push_str("<!--QA_END-->\n");
                    return Ok(text);
                }
                Ok(_) => tracing::debug!(
                    document = %name,
                    "QA parser produced no pairs; falling back to Q/A line prefixes"
                ),
                Err(error) => tracing::warn!(
                    document = %name,
                    %error,
                    "QA parser failed; falling back to Q/A line prefixes"
                ),
            }
        }
        // Fallback for binary-extracted text (PDF/DOCX/XLSX markdown).
        let qa_re = Regex::new(r"(?im)^(?:Q:|Question:|A:|Answer:|问题：|回答：|问：|答：)")?;
        let mut text = String::from("<!--QA_START-->\n");
        let mut last_q = String::new();
        for line in content.lines() {
            let t = line.trim();
            if qa_re.is_match(t) {
                if !last_q.is_empty() {
                    text.push_str(&format!("A: {}\n\n", last_q));
                    last_q.clear();
                }
                text.push_str(&format!("{}\n", t));
            } else if !t.is_empty() {
                last_q.push_str(t);
                last_q.push(' ');
            }
        }
        if !last_q.is_empty() {
            text.push_str(&format!("A: {}\n", last_q));
        }
        text.push_str("<!--QA_END-->\n");
        Ok(text)
    }
}
impl Parse for QaParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        Ok(new_document(
            name,
            self.extract(name, data)?,
            "text/plain",
            data.len(),
        ))
    }
}

// ── Resume Parser (structured extraction happens in ResumeChunker) ──

#[derive(Default)]
pub struct ResumeParser;
impl ResumeParser {
    pub fn new() -> Self {
        Self
    }
}
impl Parse for ResumeParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        let content = String::from_utf8_lossy(data).into_owned();
        Ok(new_document(name, content, "application/pdf", data.len()))
    }
}

// ── QA-mode dispatch (rag/app application-layer semantics) ───────
// Mirrors RAGFlow's chat-mode selection:
//   - `api/db/services/dialog_service.py::async_ask`:
//       is_knowledge_graph = all(kb.parser_id == ParserType.KG)
//       retriever = settings.kg_retriever if is_knowledge_graph else settings.retriever
//   - `rag/advanced_rag.py` (DeepResearcher) is the "advanced" pipeline; every
//     other parser id (naive/manual/paper/book/…) routes to the hybrid retriever.
// The RAGFlow parser vocabulary (common/constants.py ParserType): naive, laws,
// manual, paper, resume, book, qa, table, picture, one, audio, email, tag,
// knowledge_graph, presentation.

/// RAGFlow chat QA mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QaMode {
    /// Hybrid retrieval → plain LLM answer (`settings.retriever`).
    Naive,
    /// Deep-research pipeline (`rag/advanced_rag.py` DeepResearcher).
    Advanced,
    /// Knowledge-graph retrieval (`settings.kg_retriever`, all KBs use ParserType.KG).
    Graph,
}

impl QaMode {
    /// RAGFlow-style mode name.
    pub fn as_str(self) -> &'static str {
        match self {
            QaMode::Naive => "naive",
            QaMode::Advanced => "advanced",
            QaMode::Graph => "graph",
        }
    }

    /// True when every knowledge base uses the knowledge-graph parser.
    pub fn is_graph_mode(parser_ids: &[&str]) -> bool {
        !parser_ids.is_empty() && parser_ids.iter().all(|p| *p == "knowledge_graph")
    }

    /// True when any knowledge base opts into the deep-research pipeline.
    pub fn is_advanced_mode(parser_ids: &[&str]) -> bool {
        parser_ids
            .iter()
            .any(|p| matches!(*p, "advanced" | "advanced_rag" | "deep_researcher"))
    }

    /// Resolve the QA mode for a set of KB parser ids.
    ///
    /// Priority mirrors RAGFlow: graph mode when *all* KBs are KG-parsed
    /// (dialog_service.async_ask), advanced when the pipeline is explicitly
    /// requested, otherwise naive hybrid retrieval.
    pub fn resolve(parser_ids: &[&str]) -> QaMode {
        if Self::is_graph_mode(parser_ids) {
            QaMode::Graph
        } else if Self::is_advanced_mode(parser_ids) {
            QaMode::Advanced
        } else {
            QaMode::Naive
        }
    }
}




