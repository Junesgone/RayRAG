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
use crate::parser::pdf_render::{
    BBox, OCR_RENDER_DPI, POINTS_PER_INCH, PdfRenderSession, PdfRenderer, RENDER_BATCH_PAGES,
    RenderedPage,
};
use crate::parser::{Parse, new_document};
use crate::{Document, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

#[path = "pdf_layout.rs"]
mod pdf_layout;

/// Layout recognition renders pages at the same zoom (`PaddleOcrLayoutParser`
/// divides provider bboxes by `ZOOMIN = 2`) so page-image coordinates divided
/// by `ZOOMIN` land back in 72-DPI PDF points, matching position tags.
const LAYOUT_RENDER_DPI: u32 =
    crate::parser::paddleocr_layout::ZOOMIN as u32 * POINTS_PER_INCH as u32;

/// Pages rendered and submitted to the layout recognizer per streaming batch.
/// Bounded by [`RENDER_BATCH_PAGES`] (8 pages) so full-page PNG rasters are
/// released after each batch instead of keeping a whole document resident.
const LAYOUT_BATCH_PAGES: usize = RENDER_BATCH_PAGES;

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
    async fn extract_layout_content(&self, name: &str, pdf: &Arc<Vec<u8>>) -> Option<String> {
        let Some(ocr) = self.ocr.as_ref() else {
            tracing::info!(
                %name,
                "No PDF layout recognizer is configured; using the built-in PDF text layer with coordinate-based table/figure heuristics"
            );
            return None;
        };
        if !ocr.is_paddleocr() {
            tracing::info!(
                %name,
                "Configured OCR client does not expose layout blocks; using the PDF text layer with built-in layout heuristics"
            );
            return None;
        }
        // Renderer check, page count and temp-file setup all spawn or wait on
        // Ghostscript; keep them off the async worker.
        let setup = {
            let renderer = self.renderer.clone();
            let pdf_for_setup = Arc::clone(pdf);
            tokio::task::spawn_blocking(move || -> Result<(PdfRenderSession, usize)> {
                let session = PdfRenderSession::new(&renderer, pdf_for_setup.as_slice(), LAYOUT_RENDER_DPI)?;
                let page_count = crate::parser::pdf_render::page_count(pdf_for_setup.as_slice())?;
                Ok((session, page_count))
            })
            .await
        };
        let (mut session, page_count) = match setup {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                tracing::warn!(
                    %name,
                    %error,
                    "PDF page rendering is unavailable for layout recognition; falling back to the PDF text layer. Install Ghostscript (`gs`) or set RAYRAG_GS_BIN to enable page-rendered layout recognition."
                );
                return None;
            }
            Err(error) => {
                tracing::warn!(
                    %name,
                    %error,
                    "PDF layout rendering setup task failed; falling back to the PDF text layer"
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
            // Ghostscript rendering runs on the blocking pool; the batch's PNG
            // rasters are dropped as soon as their page has been OCR'd below.
            let (next_session, rendered) = match render_batch_offload(session, indices).await {
                Ok((next_session, rendered)) => (next_session, rendered),
                Err(error) => {
                    tracing::warn!(
                        %name,
                        %error,
                        "PDF page rendering task failed for layout recognition; falling back to the PDF text layer"
                    );
                    return None;
                }
            };
            session = next_session;
            let rendered = match rendered {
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
            let mut rendered_by_page: HashMap<usize, RenderedPage> = rendered
                .into_iter()
                .map(|page| (page.page_index, page))
                .collect();
            for index in first_page..last_page {
                let Some(page) = rendered_by_page.remove(&index) else {
                    tracing::warn!(
                        %name,
                        page = index + 1,
                        "PDF page rendering did not produce an image for layout recognition; falling back to the PDF text layer"
                    );
                    return None;
                };
                let page_number = (index as u32) + 1;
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
                // `page` drops here, releasing the full-page PNG before the next
                // page in the batch is processed.
            }
            first_page = last_page;
        }
        drop(session);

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
    ///
    /// Without a layout model the positioned text layer also derives built-in
    /// table/figure sections from column and image coordinates (see `pdf_layout`),
    /// keeping the historical positioned text as the fallback when nothing is
    /// detected. Blocking PDF parsing and Ghostscript rendering run on the
    /// blocking pool whenever OCR requires an async runtime.
    async fn extract_text(&self, name: &str, data: &[u8]) -> Result<String> {
        if self.ocr.is_none() {
            return extract_text_without_ocr(name, data);
        }
        // Own the bytes once so blocking tasks (`spawn_blocking` needs 'static)
        // parse and render the same payload without re-copying per batch.
        let pdf = Arc::new(data.to_vec());
        if let Some(content) = self.extract_layout_content(name, &pdf).await {
            return Ok(content);
        }
        self.extract_text_with_ocr(name, pdf).await
    }

    /// OCR-enabled text-layer path: every blocking PDF/rendering step runs on
    /// the blocking pool, glyph-clipping hybrid OCR and Form clipping stay
    /// intact, and page rasters are rendered in bounded, promptly released
    /// batches.
    async fn extract_text_with_ocr(&self, name: &str, pdf: Arc<Vec<u8>>) -> Result<String> {
        let analysis = {
            let pdf_for_analysis = Arc::clone(&pdf);
            tokio::task::spawn_blocking(move || extract_text_layer(pdf_for_analysis.as_slice()))
                .await
                .map_err(|error| {
                    anyhow::anyhow!("PDF text extraction worker task failed: {error}")
                })??
        };
        let TextLayerAnalysis {
            lines,
            image_pages: _,
            visual_pages,
            hybrid_pages,
            glyph_boxes,
            image_boxes,
            page_sizes,
        } = analysis;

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
                let mut session = match create_render_session(
                    self.renderer.clone(),
                    Arc::clone(&pdf),
                    OCR_RENDER_DPI,
                )
                .await
                {
                    Ok(session) => session,
                    Err(error) => return Err(visual_page_render_error(visual_pages[0], error)),
                };
                for batch in visual_pages.chunks(RENDER_BATCH_PAGES) {
                    let indices: Vec<usize> = batch
                        .iter()
                        .map(|number| (*number as usize).saturating_sub(1))
                        .collect();
                    let (next_session, rendered) = match render_batch_offload(session, indices).await {
                        Ok((next_session, rendered)) => (next_session, rendered),
                        Err(error) => {
                            return Err(visual_page_render_error(
                                visual_pages[0],
                                anyhow::anyhow!("PDF page rendering task failed: {error}"),
                            ));
                        }
                    };
                    session = next_session;
                    let rendered = rendered
                        .map_err(|error| visual_page_render_error(visual_pages[0], error))?;
                    let mut rendered_by_page: HashMap<usize, RenderedPage> = rendered
                        .into_iter()
                        .map(|page| (page.page_index, page))
                        .collect();
                    for number in batch {
                        let Some(page) = rendered_by_page
                            .remove(&((*number as usize).saturating_sub(1)))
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
                        // `page` drops here, releasing the full-page PNG before
                        // the next page/batch is rendered.
                    }
                }
                drop(session);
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
            match create_render_session(self.renderer.clone(), Arc::clone(&pdf), OCR_RENDER_DPI).await {
                Err(error) => tracing::warn!(
                    %error,
                    "Local PDF rendering failed; keeping the text layer for pages that also contain images"
                ),
                Ok(mut session) => {
                    'batches: for batch in hybrid_pages.chunks(RENDER_BATCH_PAGES) {
                        let indices: Vec<usize> = batch
                            .iter()
                            .map(|number| (*number as usize).saturating_sub(1))
                            .collect();
                        let (next_session, rendered) = match render_batch_offload(session, indices).await {
                            Ok((next_session, rendered)) => (next_session, rendered),
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "Local PDF rendering task failed; keeping the text layer for pages that also contain images"
                                );
                                break 'batches;
                            }
                        };
                        session = next_session;
                        let rendered = match rendered {
                            Ok(rendered) => rendered,
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "Local PDF rendering failed; keeping the text layer for pages that also contain images"
                                );
                                continue 'batches;
                            }
                        };
                        let mut rendered_by_page: HashMap<usize, RenderedPage> = rendered
                            .into_iter()
                            .map(|page| (page.page_index, page))
                            .collect();
                        for number in batch {
                            let Some(page) = rendered_by_page
                                .remove(&((*number as usize).saturating_sub(1)))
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
        }
        ocr_sections.sort_by_key(|(number, _)| *number);
        let text = build_text_content(name, &lines, &image_boxes, &page_sizes, &ocr_sections);
        if !text.trim().is_empty() {
            return Ok(text);
        }
        let pdf_for_fallback = Arc::clone(&pdf);
        tokio::task::spawn_blocking(move || fallback_raw_text(pdf_for_fallback.as_slice()))
            .await
            .map_err(|error| {
                anyhow::anyhow!("PDF fallback extraction worker task failed: {error}")
            })?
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
    ///
    /// On the no-OCR path, a multi-thread runtime delegates the blocking
    /// text-layer parse to `spawn_blocking`; without a runtime it runs inline.
    fn extract_text_blocking(&self, name: &str, data: &[u8]) -> Result<String> {
        if self.ocr.is_none() {
            if let Ok(handle) = tokio::runtime::Handle::try_current()
                && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            {
                let name = name.to_owned();
                let data = data.to_vec();
                return tokio::task::block_in_place(|| {
                    handle.block_on(async move {
                        tokio::task::spawn_blocking(move || {
                            extract_text_without_ocr(&name, &data)
                        })
                        .await
                        .map_err(|error| {
                            anyhow::anyhow!("PDF text extraction worker task failed: {error}")
                        })?
                    })
                });
            }
            return extract_text_without_ocr(name, data);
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

/// Blocking text-layer analysis of one PDF, run on the blocking pool.
struct TextLayerAnalysis {
    lines: Vec<pdf_text::PositionedLine>,
    image_pages: std::collections::BTreeSet<u32>,
    visual_pages: Vec<u32>,
    hybrid_pages: Vec<u32>,
    glyph_boxes: BTreeMap<u32, Vec<BBox>>,
    image_boxes: BTreeMap<u32, Vec<BBox>>,
    page_sizes: BTreeMap<u32, (f64, f64)>,
}

fn extract_text_without_ocr(name: &str, data: &[u8]) -> Result<String> {
    tracing::info!(
        %name,
        "No PDF layout recognizer is configured; using the built-in positioned text layer with coordinate-based table/figure heuristics"
    );
    let analysis = extract_text_layer(data)?;
    if !analysis.visual_pages.is_empty() {
        anyhow::bail!(
            "No text extracted from PDF page {} containing image or Form content. The built-in parser cannot render this page for OCR without a configured OCR client and Ghostscript (`gs`). Select an OCR document layout backend in the dataset parser settings (layout_recognize), configure its API URL, credentials and model, then reparse the whole document. A generic image OCR client does not provide PDF rendering. PDF 第 {} 页含图像或 Form 内容但未提取到文字，请选择支持 PDF 的 OCR 文档解析后端并配置服务地址、凭据和模型后重新解析全文。",
            analysis.visual_pages[0],
            analysis.visual_pages[0]
        );
    }
    let text = build_text_content(
        name,
        &analysis.lines,
        &analysis.image_boxes,
        &analysis.page_sizes,
        &[],
    );
    if !text.trim().is_empty() {
        return Ok(text);
    }
    fallback_raw_text(data)
}

fn extract_text_layer(data: &[u8]) -> Result<TextLayerAnalysis> {
    let doc = super::pdf_stream::load_document(data)?;
    let extraction = pdf_text::try_extract_positioned(&doc)?;
    let pdf_text::PositionedExtraction {
        lines,
        image_pages,
        glyph_boxes,
        image_boxes,
        page_sizes,
    } = extraction;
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
    Ok(TextLayerAnalysis {
        lines,
        image_pages,
        visual_pages,
        hybrid_pages,
        glyph_boxes,
        image_boxes,
        page_sizes,
    })
}

/// Validate the parts of a PDF that Docling's text-layer reader accepts but
/// RayRAG's native parser must report: undecodable page streams, structurally
/// damaged `/ToUnicode` CMaps and (when Docling cannot run its ML/OCR layout
/// pipeline) pages that carry only images or Form XObjects. The embedded
/// Docling path calls this after a successful conversion; an error makes the
/// pipeline fall back to the native parser and its actionable diagnostics.
pub(crate) fn validate_embedded_docling_pdf(
    name: &str,
    data: &[u8],
    allow_visual_pages: bool,
    empty_pages: &[usize],
) -> Result<()> {
    let doc = super::pdf_stream::load_document(data)?;
    let limit = super::pdf_stream::stream_limit_bytes();
    let mut pages: Vec<(u32, lopdf::ObjectId)> = doc
        .get_pages()
        .iter()
        .map(|(number, id)| (*number, *id))
        .collect();
    pages.sort_by_key(|(number, _)| *number);
    let mut damaged = Vec::new();
    for (number, page_id) in &pages {
        let what = format!("PDF page {number} content");
        if let Err(error) = super::pdf_stream::page_content_limited(&doc, *page_id, limit, &what) {
            damaged.push(error.to_string());
        }
    }
    if !damaged.is_empty() {
        anyhow::bail!(
            "{name}: unreadable PDF page content ({}). Repair or export the PDF and upload it again, or select a configured OCR parser.",
            damaged.join("; ")
        );
    }
    super::pdf_text::validate_font_mappings(&doc).map_err(|error| {
        anyhow::anyhow!(
            "{name}: damaged PDF font mapping ({error}). Repair or export the PDF with embedded fonts and upload it again, or select a configured OCR parser."
        )
    })?;
    if !empty_pages.is_empty() {
        let analysis = extract_text_layer(data)?;
        if !analysis.visual_pages.is_empty() && !allow_visual_pages {
            let page = analysis.visual_pages[0];
            anyhow::bail!(
                "No text extracted from PDF page {page} containing image or Form content. The built-in parser cannot render this page for OCR without a configured OCR client and Ghostscript (`gs`). Select an OCR document layout backend in the dataset parser settings (layout_recognize), configure its API URL, credentials and model, then reparse the whole document. A generic image OCR client does not provide PDF rendering. PDF 第 {page} 页含图像或 Form 内容但未提取到文字，请选择支持 PDF 的 OCR 文档解析后端并配置服务地址、凭据和模型后重新解析全文。"
            );
        }
    }
    Ok(())
}

fn build_text_content(
    name: &str,
    lines: &[pdf_text::PositionedLine],
    image_boxes: &BTreeMap<u32, Vec<BBox>>,
    page_sizes: &BTreeMap<u32, (f64, f64)>,
    ocr_sections: &[(u32, String)],
) -> String {
    let ocr_pages: HashSet<u32> = ocr_sections.iter().map(|(number, _)| *number).collect();
    let base = pdf_layout::render_builtin_layout(name, lines, image_boxes, page_sizes, &ocr_pages)
        .unwrap_or_else(|| pdf_text::tagged_content(lines));
    let mut text = String::new();
    if !base.trim().is_empty() {
        text.push_str(&base);
    }
    for (number, ocr_text) in ocr_sections {
        if !text.is_empty() {
            text.push('\n');
        }
        tracing::info!(page = number, "Using OCR text for PDF page");
        text.push_str(ocr_text);
    }
    text
}

fn visual_page_render_error(first_page: u32, error: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!(
        "No text extracted from PDF page {} containing image or Form content, and local page rendering failed: {error} Select a configured PDF-capable OCR document layout backend (layout_recognize) or install Ghostscript for local rendering, then reparse. PDF 第 {} 页含图像或 Form 内容但未提取到文字，本地页面渲染失败，请安装 Ghostscript（gs）或设置 RAYRAG_GS_BIN，或选择支持 PDF 的 OCR 解析后端后重新解析。",
        first_page,
        first_page
    )
}

fn fallback_raw_text(data: &[u8]) -> Result<String> {
    let doc = super::pdf_stream::load_document(data)?;
    let mut text = String::new();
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

async fn create_render_session(
    renderer: PdfRenderer,
    pdf: Arc<Vec<u8>>,
    dpi: u32,
) -> Result<PdfRenderSession> {
    tokio::task::spawn_blocking(move || PdfRenderSession::new(&renderer, pdf.as_slice(), dpi))
        .await
        .map_err(|error| anyhow::anyhow!("PDF page rendering setup task failed: {error}"))?
}

async fn render_batch_offload(
    session: PdfRenderSession,
    indices: Vec<usize>,
) -> std::result::Result<(PdfRenderSession, Result<Vec<RenderedPage>>), tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        let mut session = session;
        let result = session.render_batch(&indices);
        (session, result)
    })
    .await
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


