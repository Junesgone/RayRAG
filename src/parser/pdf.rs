//! PDF parser — ported from RAGFlow's `deepdoc/parser/pdf_parser.py`.
//!
//! Extracts text from PDF documents. For now, a simple text extraction.
//! When OCR client is available, page images get OCR'd for better results.
//!
//! Also mirrors RAGFlow's PDF outline handling: `deepdoc/parser/utils.py
//! extract_pdf_outlines` walks the outline tree and produces
//! (title, depth, page) entries, which `rag/svr/task_executor_refactor/
//! chunk_builder.py` persists onto the document metadata as transient
//! `__outline__` on the first chunk. Here the outline is attached to
//! [`Document::metadata`] under the same key.

use crate::ocr::OcrClient;
use crate::parser::pdf_text;
use crate::parser::pdf_render::{OCR_RENDER_DPI, POINTS_PER_INCH, PdfRenderer};
use crate::parser::{Parse, new_document};
use crate::{Document, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Layout recognition renders pages at the same zoom (`PaddleOcrLayoutParser`
/// divides provider bboxes by `ZOOMIN = 2`) so page-image coordinates divided
/// by `ZOOMIN` land back in 72-DPI PDF points, matching position tags.
const LAYOUT_RENDER_DPI: u32 =
    crate::parser::paddleocr_layout::ZOOMIN as u32 * POINTS_PER_INCH as u32;

/// Pages rendered and submitted to the layout recognizer per batch, matching
/// upstream `PDF_PARSER_PAGE_BATCH_SIZE`'s default of 50.
const LAYOUT_BATCH_PAGES: usize = 50;

/// One PDF outline (bookmark) entry, mirroring RAGFlow's
/// `{"title": ..., "depth": ...}` dicts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutlineEntry {
    /// Bookmark title.
    pub title: String,
    /// Nesting depth (0 = top level).
    pub depth: usize,
    /// 1-based destination page number (0 when unresolvable).
    pub page: usize,
}

pub struct PdfParser {
    ocr: Option<OcrClient>,
    renderer: PdfRenderer,
    /// Typed-section mode used for layout blocks returned by a layout-capable
    /// OCR client (mirrors upstream `parse_method`: `raw` keeps bare tagged
    /// text, `manual`/`pipeline` prefix each text section with `[label] `,
    /// `paper` concatenates content and tag).
    layout_method: crate::parser::paddleocr_layout::ParseMethod,
}

impl Default for PdfParser {
    fn default() -> Self {
        Self::new()
    }
}

impl PdfParser {
    pub fn new() -> Self {
        Self {
            ocr: None,
            renderer: PdfRenderer::from_env(),
            layout_method: crate::parser::paddleocr_layout::ParseMethod::Raw,
        }
    }

    /// Create a PDF parser with OCR support.
    pub fn with_ocr(ocr_client: OcrClient) -> Self {
        Self {
            ocr: Some(ocr_client),
            renderer: PdfRenderer::from_env(),
            layout_method: crate::parser::paddleocr_layout::ParseMethod::Raw,
        }
    }

    /// Select the upstream `parse_method` typed-section shape used when a
    /// layout-capable OCR client returns pages of `title`/`text`/`table`/
    /// `figure` blocks.
    pub fn with_layout_parse_method(
        mut self,
        method: crate::parser::paddleocr_layout::ParseMethod,
    ) -> Self {
        self.layout_method = method;
        self
    }

    /// Override the local page renderer (used by tests to exercise the
    /// missing-Ghostscript fallback without touching process environment).
    pub fn with_renderer(mut self, renderer: PdfRenderer) -> Self {
        self.renderer = renderer;
        self
    }

    /// Extract the PDF outline tree (bookmarks) as `(title, depth, page)`
    /// entries, mirroring RAGFlow `extract_pdf_outlines`. Returns `Ok(vec![])`
    /// when the document has no outline or it cannot be parsed.
    pub fn extract_outlines(data: &[u8]) -> Result<Vec<OutlineEntry>> {
        let doc = super::pdf_stream::load_document(data)?;
        let mut named_destinations = indexmap::IndexMap::new();
        let outlines = match doc.get_outlines(None, None, &mut named_destinations) {
            Ok(Some(outlines)) => outlines,
            _ => return Ok(vec![]),
        };

        // page-object-id → 1-based page number, for resolving destinations.
        let page_ids: HashMap<u32, u32> = doc
            .get_pages()
            .iter()
            .map(|(&page_num, &(page_id, _))| (page_id, page_num))
            .collect();

        let mut entries = Vec::new();
        fn walk(
            nodes: &[lopdf::Outline],
            depth: usize,
            page_ids: &HashMap<u32, u32>,
            entries: &mut Vec<OutlineEntry>,
        ) {
            for node in nodes {
                match node {
                    lopdf::Outline::Destination(dest) => {
                        let title = dest
                            .title()
                            .ok()
                            .and_then(|t| t.as_str().ok())
                            .map(String::from_utf8_lossy)
                            .unwrap_or_default()
                            .into_owned();
                        let page = dest
                            .page()
                            .ok()
                            .and_then(|p| p.as_reference().ok())
                            .and_then(|id| page_ids.get(&id.0).copied())
                            .unwrap_or(0) as usize;
                        entries.push(OutlineEntry { title, depth, page });
                    }
                    lopdf::Outline::SubOutlines(sub) => walk(sub, depth + 1, page_ids, entries),
                }
            }
        }
        walk(&outlines, 0, &page_ids, &mut entries);
        Ok(entries)
    }

    /// Layout-first PDF structure recognition when the configured OCR client
    /// exposes a layout recognizer (PaddleOCR): render pages at `ZOOMIN` scale,
    /// ask the layout model for `title`/`text`/`table`/`figure` blocks, and
    /// render them as upstream-typed sections with position tags.
    ///
    /// Returns `None` (after an explicit log) whenever the layout recognizer is
    /// unconfigured, page rendering is unavailable, the model request fails or
    /// yields no usable blocks, so callers safely fall back to the text layer.
    async fn extract_layout_content(&self, name: &str, data: &[u8]) -> Option<String> {
        let Some(ocr) = self.ocr.as_ref() else {
            tracing::info!(
                %name,
                "No PDF layout recognizer is configured; using the PDF text layer"
            );
            return None;
        };
        if !ocr.is_paddleocr() {
            tracing::info!(
                %name,
                "Configured OCR client does not expose layout blocks; using the PDF text layer"
            );
            return None;
        }
        if let Err(error) = self.renderer.check() {
            tracing::warn!(
                %name,
                %error,
                "PDF page rendering is unavailable for layout recognition; falling back to the PDF text layer. Install Ghostscript (`gs`) or set RAYRAG_GS_BIN to enable page-rendered layout recognition."
            );
            return None;
        }
        let page_count = match crate::parser::pdf_render::page_count(data) {
            Ok(page_count) => page_count,
            Err(error) => {
                tracing::warn!(
                    %name,
                    %error,
                    "Cannot read the PDF page count for layout recognition; falling back to the PDF text layer"
                );
                return None;
            }
        };
        if page_count == 0 {
            tracing::warn!(
                %name,
                "PDF has no pages for layout recognition; falling back to the PDF text layer"
            );
            return None;
        }

        let mut blocks = Vec::new();
        let mut first_page = 0usize;
        while first_page < page_count {
            let last_page = (first_page + LAYOUT_BATCH_PAGES).min(page_count);
            let indices: Vec<usize> = (first_page..last_page).collect();
            let rendered = match self
                .renderer
                .render_pages(data, &indices, LAYOUT_RENDER_DPI)
            {
                Ok(rendered) => rendered,
                Err(error) => {
                    tracing::warn!(
                        %name,
                        %error,
                        "PDF page rendering failed for layout recognition; falling back to the PDF text layer"
                    );
                    return None;
                }
            };
            let mut rendered_by_page: HashMap<usize, _> = rendered
                .into_iter()
                .map(|page| (page.page_index, page))
                .collect();
            for index in &indices {
                let Some(page) = rendered_by_page.remove(index) else {
                    tracing::warn!(
                        %name,
                        page = *index + 1,
                        "PDF page rendering did not produce an image for layout recognition; falling back to the PDF text layer"
                    );
                    return None;
                };
                let page_number = (*index as u32) + 1;
                let file_name = format!("page-{page_number}.png");
                match ocr.paddleocr_layout_file(&file_name, &page.png).await {
                    Ok(mut page_blocks) => {
                        // A single rendered page is submitted as its own job, so
                        // the provider reports page 1; restore the document page.
                        for block in &mut page_blocks {
                            block.page = page_number;
                        }
                        blocks.extend(page_blocks);
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            %name,
                            page = page_number,
                            "PDF layout recognition failed; falling back to the PDF text layer"
                        );
                        return None;
                    }
                }
            }
            first_page = last_page;
        }

        if blocks.is_empty() {
            tracing::warn!(
                %name,
                "PDF layout recognition returned no blocks; falling back to the PDF text layer"
            );
            return None;
        }
        let content = crate::parser::paddleocr_layout::render_layout_content(
            &blocks,
            self.layout_method,
        );
        if content.trim().is_empty() {
            tracing::warn!(
                %name,
                "PDF layout recognition produced no usable blocks; falling back to the PDF text layer"
            );
            return None;
        }
        tracing::info!(
            %name,
            pages = page_count,
            blocks = blocks.len(),
            "Using layout-recognized PDF structure (title/text/table/figure sections with position tags)"
        );
        Some(content)
    }

    /// Extract text from PDF bytes using lopdf.
    ///
    /// The positioned pass (`pdf_text`) wins whenever it finds text, because it
    /// decodes subset fonts through `/ToUnicode` and keeps each line's box, which
    /// the chunker projects into `position_int`. The raw operator walk stays as
    /// the fallback for streams the interpreter cannot follow.
    ///
    /// When the configured OCR client exposes a layout recognizer (PaddleOCR),
    /// [`Self::extract_layout_content`] runs first and its structured sections
    /// become the document content, mirroring upstream
    /// `RAGFlowPdfParser.__call__` layout-then-table/figure extraction. Every
    /// failure path logs and falls back to the text-layer extraction below.
    async fn extract_text(&self, name: &str, data: &[u8]) -> Result<String> {
        if let Some(content) = self.extract_layout_content(name, data).await {
            return Ok(content);
        }
        let doc = super::pdf_stream::load_document(data)?;
        let pdf_text::PositionedExtraction {
            lines,
            image_pages,
            glyph_boxes,
        } = pdf_text::try_extract_positioned(&doc)?;
        let text_pages: std::collections::HashSet<usize> =
            lines.iter().map(|line| line.page).collect();
        let mut visual_pages: Vec<u32> = Vec::new();
        // Pages that carry both a text layer and raster content: the text pass
        // covers the text layer only, so OCR fills in the image body when an
        // OCR client is configured (upstream merges OCR boxes into pdfplumber
        // chars on the same page).
        let mut hybrid_pages: Vec<u32> = Vec::new();
        for (number, page_id) in doc.get_pages() {
            if text_pages.contains(&(number as usize)) {
                if image_pages.contains(&number) {
                    hybrid_pages.push(number);
                }
                continue;
            }
            let bytes = super::pdf_stream::page_content_limited(
                &doc,
                page_id,
                super::pdf_stream::stream_limit_bytes(),
                &format!("PDF page {number} content"),
            )?;
            let (stripped, had_inline_image) = super::pdf_inline::strip_inline_images(
                &bytes,
                &format!("PDF page {number} content"),
            )?;
            let content = lopdf::content::Content::decode(&stripped)
                .map_err(|error| anyhow::anyhow!("PDF page {number}: {error}"))?;
            if !content_to_text(&content).trim().is_empty() {
                anyhow::bail!(
                    "PDF page {number} draws text with no usable Unicode output. Repair or export the PDF with embedded fonts and a ToUnicode map, upload it again, or select a configured OCR document parser (layout_recognize)."
                );
            }
            if had_inline_image
                || content
                    .operations
                    .iter()
                    .any(|operation| operation.operator == "Do")
            {
                visual_pages.push(number);
            }
        }

        // Image/Form-only pages have no text layer. When an OCR client that
        // accepts page images is configured, render those pages locally with
        // Ghostscript (upstream `RAGFlowPdfParser` renders at zoomin=3 before
        // OCR) and feed each page image to the client. Without an OCR client
        // or Ghostscript the document fails with actionable guidance instead of
        // indexing an empty page.
        let mut ocr_sections: Vec<(u32, String)> = Vec::new();
        let mut ocr_attempted = false;
        let use_ocr = if !visual_pages.is_empty() || !hybrid_pages.is_empty() {
            match self.ocr.as_ref() {
                Some(ocr) if !ocr.is_opendataloader() => {
                    ocr_attempted = true;
                    match ocr.health().await {
                        Ok(true) => true,
                        Ok(false) => {
                            tracing::warn!(
                                "OCR backend reports unhealthy; cannot OCR image-only PDF pages"
                            );
                            false
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                "OCR health check failed; cannot OCR image-only PDF pages"
                            );
                            false
                        }
                    }
                }
                Some(_) => {
                    if !visual_pages.is_empty() {
                        tracing::warn!(
                            "Configured OCR backend does not accept rendered page images; cannot OCR image-only PDF pages locally"
                        );
                    } else {
                        tracing::warn!(
                            "Configured OCR backend does not accept rendered page images; keeping the text layer on pages that also contain images"
                        );
                    }
                    false
                }
                None => false,
            }
        } else {
            false
        };
        if !visual_pages.is_empty() {
            if use_ocr {
                let ocr = self.ocr.as_ref().expect("OCR availability checked above");
                let page_indices: Vec<usize> = visual_pages
                    .iter()
                    .map(|number| (*number as usize).saturating_sub(1))
                    .collect();
                let rendered = self
                    .renderer
                    .render_pages(data, &page_indices, OCR_RENDER_DPI)
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "No text extracted from PDF page {} containing image or Form content, and local page rendering failed: {error} Select a configured PDF-capable OCR document layout backend (layout_recognize) or install Ghostscript for local rendering, then reparse. PDF 第 {} 页含图像或 Form 内容但未提取到文字，本地页面渲染失败，请安装 Ghostscript（gs）或设置 RAYRAG_GS_BIN，或选择支持 PDF 的 OCR 解析后端后重新解析。",
                            visual_pages[0],
                            visual_pages[0]
                        )
                    })?;
                let rendered_by_page: std::collections::HashMap<usize, _> = rendered
                    .into_iter()
                    .map(|page| (page.page_index, page))
                    .collect();
                for number in &visual_pages {
                    let Some(page) = rendered_by_page
                        .get(&((*number as usize).saturating_sub(1)))
                    else {
                        anyhow::bail!(
                            "Local PDF rendering did not produce an image for page {number}; repair or export the PDF and reparse"
                        );
                    };
                    let file_name = format!("page-{number}.png");
                    match ocr.ocr_file(&file_name, &page.png).await {
                        Ok(text) if !text.trim().is_empty() => {
                            ocr_sections.push((*number, text.trim().to_owned()));
                        }
                        Ok(_) => tracing::warn!(
                            page = number,
                            "OCR returned no text for rendered PDF page"
                        ),
                        Err(error) => {
                            anyhow::bail!(
                                "PDF page {number} OCR failed: {error}. Check RAYRAG_OCR_PROVIDER, RAYRAG_OCR_BASE_URL and provider credentials, or select a configured PDF-capable OCR layout backend (layout_recognize), then reparse. PDF 第 {number} 页 OCR 失败，请检查 OCR 客户端地址、凭据与模型配置后重新解析。"
                            );
                        }
                    }
                }
            }
            if ocr_sections.is_empty() {
                let detail = if ocr_attempted && use_ocr {
                    " The configured OCR client returned no text for the rendered page(s)."
                } else {
                    ""
                };
                anyhow::bail!(
                    "No text extracted from PDF page {} containing image or Form content. The built-in parser cannot render this page for OCR without a configured OCR client and Ghostscript (`gs`). Select an OCR document layout backend in the dataset parser settings (layout_recognize), configure its API URL, credentials and model, then reparse the whole document. A generic image OCR client does not provide PDF rendering.{detail} PDF 第 {} 页含图像或 Form 内容但未提取到文字，请选择支持 PDF 的 OCR 文档解析后端并配置服务地址、凭据和模型后重新解析全文。",
                    visual_pages[0],
                    visual_pages[0]
                );
            }
        }
        // Same-page text/image coverage: a hybrid page keeps its text layer and
        // additionally OCRs the rendered page for the image body. Unlike an
        // image-only page this is best-effort — the text layer still indexes
        // when rendering or OCR is unavailable. Before OCR, the already-extracted
        // text-layer glyphs are painted white on the raster (pdfplumber-style
        // glyph clipping), so the OCR pass reads only the image content; OCR
        // lines still covered by the text layer are dropped as a fallback when
        // clipping is unavailable and so the page is never duplicated.
        if !hybrid_pages.is_empty() && use_ocr {
            let ocr = self.ocr.as_ref().expect("OCR availability checked above");
            let zoom = f64::from(OCR_RENDER_DPI) / POINTS_PER_INCH;
            let page_indices: Vec<usize> = hybrid_pages
                .iter()
                .map(|number| (*number as usize).saturating_sub(1))
                .collect();
            match self.renderer.render_pages(data, &page_indices, OCR_RENDER_DPI) {
                Err(error) => tracing::warn!(
                    %error,
                    "Local PDF rendering failed; keeping the text layer for pages that also contain images"
                ),
                Ok(rendered) => {
                    let rendered_by_page: std::collections::HashMap<usize, _> = rendered
                        .into_iter()
                        .map(|page| (page.page_index, page))
                        .collect();
                    for number in &hybrid_pages {
                        let Some(page) = rendered_by_page
                            .get(&((*number as usize).saturating_sub(1)))
                        else {
                            tracing::warn!(
                                page = number,
                                "Local PDF rendering did not produce an image for page; keeping text layer"
                            );
                            continue;
                        };
                        let file_name = format!("page-{number}.png");
                        let clipped;
                        let ocr_png = match glyph_boxes.get(number) {
                            Some(glyphs) if !glyphs.is_empty() => {
                                match page.clip_glyphs(glyphs, zoom) {
                                    Ok(png) => {
                                        clipped = png;
                                        clipped.as_slice()
                                    }
                                    Err(error) => {
                                        tracing::warn!(
                                            %error,
                                            page = number,
                                            "Could not clip PDF text-layer glyphs from the rendered page; OCR reads the full page and duplicate lines are merged by text"
                                        );
                                        page.png.as_slice()
                                    }
                                }
                            }
                            _ => page.png.as_slice(),
                        };
                        match ocr.ocr_file(&file_name, ocr_png).await {
                            Ok(text) if !text.trim().is_empty() => {
                                let existing = lines
                                    .iter()
                                    .filter(|line| line.page == *number as usize)
                                    .map(|line| line.text.as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                let merged = merge_hybrid_ocr_text(&existing, &text);
                                if merged.is_empty() {
                                    tracing::debug!(
                                        page = number,
                                        "OCR text duplicates the PDF text layer"
                                    );
                                } else {
                                    ocr_sections.push((*number, merged));
                                }
                            }
                            Ok(_) => tracing::warn!(
                                page = number,
                                "OCR returned no text for rendered PDF page with text and images"
                            ),
                            Err(error) => tracing::warn!(
                                %error,
                                page = number,
                                "OCR failed for rendered PDF page with text and images; keeping text layer"
                            ),
                        }
                    }
                }
            }
        }
        ocr_sections.sort_by_key(|(number, _)| *number);
        let tagged = pdf_text::tagged_content(&lines);
        let mut text = String::new();
        if !tagged.trim().is_empty() {
            text.push_str(&tagged);
        }
        for (number, ocr_text) in &ocr_sections {
            if !text.is_empty() {
                text.push('\n');
            }
            tracing::info!(page = number, "Using OCR text for PDF page");
            text.push_str(ocr_text);
        }
        if !text.trim().is_empty() {
            return Ok(text);
        }

        // Raw operator fallback for streams the positioned pass could not follow.
        for (page_num, &page_id) in &doc.get_pages() {
            // Decoded with a size cap: `get_and_decode_page_content` inflates the page
            // stream without a ceiling, so a few kilobytes of PDF can describe
            // gigabytes of content.
            match super::pdf_stream::page_content_limited(
                &doc,
                page_id,
                super::pdf_stream::stream_limit_bytes(),
                &format!("PDF page {page_num} content"),
            )
            .and_then(|bytes| {
                let (stripped, _) = super::pdf_inline::strip_inline_images(
                    &bytes,
                    &format!("PDF page {page_num} content"),
                )?;
                lopdf::content::Content::decode(&stripped)
                    .map_err(|error| anyhow::anyhow!("PDF page {page_num}: {error}"))
            }) {
                Ok(content) => {
                    let page_text = content_to_text(&content);
                    let next_size = (text.len() as u64)
                        .saturating_add(page_text.len() as u64)
                        .saturating_add(1);
                    anyhow::ensure!(
                        next_size <= super::pdf_stream::stream_limit_bytes(),
                        "PDF page {page_num} fallback text exceeds the RAYRAG_PDF_STREAM_LIMIT_BYTES document budget. Repair or export the PDF with embedded fonts and upload it again, or select a configured OCR parser."
                    );
                    text.push_str(&page_text);
                    text.push('\n');
                }
                // A refusal must be visible: silence here would look like an empty page.
                Err(error) => return Err(error),
            }
        }

        Ok(text)
    }

    /// Drive [`Self::extract_text`] from the synchronous `Parse` interface.
    ///
    /// Parsing runs on the server's own worker threads, so a nested
    /// `Runtime::block_on` is a hard panic ("Cannot start a runtime from within a
    /// runtime"): without an OCR client there is nothing to await, and with one
    /// the current runtime is borrowed through `block_in_place` instead. A
    /// current-thread runtime (for example a plain `#[tokio::test]`) cannot use
    /// `block_in_place`, so OCR runs on a scoped helper thread with its own
    /// runtime and the result is joined back.
    fn extract_text_blocking(&self, name: &str, data: &[u8]) -> Result<String> {
        if self.ocr.is_none() {
            return futures_lite_block_on(self.extract_text(name, data));
        }
        match tokio::runtime::Handle::try_current() {
            Ok(handle)
                if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(|| handle.block_on(self.extract_text(name, data)))
            }
            Ok(_) => std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?
                            .block_on(self.extract_text(name, data))
                    })
                    .join()
                    .map_err(|_| anyhow::anyhow!("PDF OCR worker thread panicked"))?
            }),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(self.extract_text(name, data)),
        }
    }
}

/// Run a future that never actually awaits anything external to completion.
///
/// `extract_text` is async only because of the optional OCR health probe; on the
/// no-OCR path every awaited call resolves immediately, so a parked, unpolled
/// future still yields its value. The helper keeps that path free of a nested
/// runtime entirely.
fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

impl Parse for PdfParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        let content = self.extract_text_blocking(name, data)?;
        let mut doc = new_document(name, content, "application/pdf", data.len());
        // Position tags in the content flip the chunker into position-aware mode
        // (`_rayrag_ragflow_position_tags`): `naive_merge` then strips the tags
        // from the visible text and writes `position_int` / `page_num_int` /
        // `top_int` onto every chunk, exactly like upstream's DeepDOC parsers.
        if doc.content.contains("@@") && doc.content.contains("##") {
            doc.metadata.insert(
                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                "true".to_string(),
            );
        }
        // RAGFlow transient `__outline__`: attach the PDF outline tree to the
        // document metadata (mirrors naive.py attaching it to chunks[0]).
        let outlines = Self::extract_outlines(data)?;
        if !outlines.is_empty() {
            doc.metadata.insert(
                "__outline__".to_string(),
                serde_json::to_string(&outlines).unwrap_or_default(),
            );
        }
        Ok(doc)
    }
}

/// Simple PDF content stream to text (extracts text operators).
fn content_to_text(content: &lopdf::content::Content) -> String {
    let mut text = String::new();
    for op in &content.operations {
        match op.operator.as_ref() {
            "Tj" | "TJ" | "'" | "\"" => {
                for operand in &op.operands {
                    if let lopdf::Object::String(s, _) = operand
                        && let Ok(t) = std::str::from_utf8(s)
                    {
                        text.push_str(t);
                    }
                }
            }
            _ => {}
        }
    }
    text
}

/// Public version for external use (e.g. mineru parser).
pub fn content_to_text_page(content: &lopdf::content::Content) -> String {
    content_to_text(content)
}

/// Normalize text for same-page OCR de-duplication: lowercase alphanumerics
/// separated by single spaces; punctuation and whitespace runs collapse to one
/// boundary so minor layout differences still match the text layer.
fn normalize_ocr_text(text: &str) -> String {
    let mut normalized = String::new();
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            pending_space = false;
            normalized.extend(ch.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    normalized
}

/// Keep only OCR lines whose normalized text is not already covered as a run
/// of whole tokens in the page's text layer.
fn merge_hybrid_ocr_text(existing: &str, ocr: &str) -> String {
    let existing = normalize_ocr_text(existing);
    if existing.is_empty() {
        return ocr.trim().to_owned();
    }
    let haystack = format!(" {existing} ");
    let mut merged = Vec::new();
    for line in ocr.lines() {
        let normalized = normalize_ocr_text(line);
        if normalized.is_empty() {
            continue;
        }
        let needle = format!(" {normalized} ");
        if !haystack.contains(&needle) {
            merged.push(line.trim());
        }
    }
    merged.join("\n")
}


