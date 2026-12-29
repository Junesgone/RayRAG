//! Positioned PDF text extraction — the geometry half of RAGFlow's
//! `deepdoc/parser/pdf_parser.py`.
//!
//! Upstream reads text with pdfplumber, keeps every layout box as
//! `{"page_number", "x0", "x1", "top", "bottom"}` (points, `top` measured down
//! from the top of the page) and appends a position tag to each box's text:
//!
//! ```text
//! @@{page}\t{x0:.1f}\t{x1:.1f}\t{top:.1f}\t{bottom:.1f}##
//! ```
//!
//! (`pdf_parser.py::_line_tag`; a box that spills onto the next page carries the
//! range `page-page+1`.) `naive_merge` then strips the tags from the visible
//! content and projects them into the `position_int` / `page_num_int` /
//! `top_int` chunk metadata, which is what the chunk and retrieval APIs return
//! and what the web previewer overlays on the rendered page.
//!
//! RayRAG has no layout model, so the boxes here are **text line** boxes built
//! from the content stream itself: every `Tj`/`TJ`/`'`/`"` run is positioned
//! through the text and graphics matrices, runs sharing a baseline merge into a
//! line, and the line box is the union of its runs. Font metrics come from the
//! embedded `/Widths` (simple fonts) or `/W` + `/DW` (CID fonts), and text is
//! decoded through `/ToUnicode` when the font ships one — so subset Identity-H
//! fonts no longer come out as glyph indices.

use lopdf::{Dictionary, Document, Object};
use crate::parser::pdf_render::BBox;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;

/// Cap on painted Image XObject regions retained per page for built-in layout
/// heuristics. A page cannot retain unbounded figure boxes (a content stream
/// may paint the same image repeatedly), so the per-page operation budget is
/// paired with this tighter bound.
const MAX_IMAGE_BOXES_PER_PAGE: usize = 2048;

/// One extracted text line with its page-local box in PDF points.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionedLine {
    /// 1-based page number, matching the tag convention.
    pub page: usize,
    /// Left edge (points from the page's left edge).
    pub x0: f64,
    /// Right edge.
    pub x1: f64,
    /// Distance from the page's top edge to the top of the line.
    pub top: f64,
    /// Distance from the page's top edge to the bottom of the line.
    pub bottom: f64,
    /// The line's text.
    pub text: String,
    /// Height of the page the line sits on, in points. The paragraph merge
    /// needs it to rebuild upstream's cumulative page heights.
    pub page_height: f64,
    /// Horizontal cells split by wide gaps inside the line. Empty for ordinary
    /// single-column prose; populated only when a line contains multiple runs
    /// separated by a table-like gap, so built-in layout heuristics can detect
    /// aligned table rows without retaining per-glyph boxes for every page.
    pub cells: Vec<LineCell>,
}

/// One horizontal cell (columns of a table row) inside a [`PositionedLine`].
#[derive(Debug, Clone, PartialEq)]
pub struct LineCell {
    /// Left edge in PDF points.
    pub x0: f64,
    /// Right edge in PDF points.
    pub x1: f64,
    /// Cell text.
    pub text: String,
}

impl PositionedLine {
    /// Upstream `_line_tag`: one tag per box, one decimal place.
    ///
    /// Coordinates are clamped at zero because the tag regex both upstream
    /// (`@@[0-9-]+\t[0-9.\t]+##`) and in [`crate::chunk::position`] refuses a
    /// minus sign inside the coordinate fields; a glyph poking out of the page
    /// box would otherwise silently lose its tag.
    pub fn tag(&self) -> String {
        format!(
            "@@{}\t{:.1}\t{:.1}\t{:.1}\t{:.1}##",
            self.page,
            self.x0.max(0.0),
            self.x1.max(0.0),
            self.top.max(0.0),
            self.bottom.max(0.0)
        )
    }

    /// `text@@page\t...##` — the unit `naive_merge` splits and re-merges.
    pub fn tagged_text(&self) -> String {
        format!("{}{}", self.text, self.tag())
    }
}

/// Zoom the upstream parser renders page images at (`RAGFlowPdfParser.__call__`
/// passes `zoomin=3`). Page boxes are measured in points, so the same factor
/// scales them into the pixel heights `_line_tag` compares against.
const ZOOM: f64 = 3.0;

/// Assemble the parsed document content the way `rag/flow/parser/parser.py`
/// does: merge the line boxes into paragraph boxes (`_concat_downward` sorts,
/// `_naive_vertical_merge` joins lines that belong together) and append
/// `_line_tag`'s position tag to every surviving box.
///
/// The result is the text `naive_merge` chunks: it splits on newlines, merges
/// sections up to the token budget, strips the tags from the visible text and
/// projects them into each chunk's `position_int`.
pub fn tagged_content(lines: &[PositionedLine]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let page_count = lines.iter().map(|line| line.page).max().unwrap_or(1);
    let mut page_heights = vec![0.0_f64; page_count];
    for line in lines {
        if let Some(slot) = page_heights.get_mut(line.page.saturating_sub(1)) {
            *slot = slot.max(line.page_height);
        }
    }
    // `page_cum_height` is the running total *before* each page, in points.
    let mut cumulative = vec![0.0_f64; page_count];
    let mut running = 0.0;
    for (index, height) in page_heights.iter().enumerate() {
        cumulative[index] = running;
        running += height;
    }
    let page_heights_px: Vec<f64> = page_heights.iter().map(|height| height * ZOOM).collect();

    let mut boxes: Vec<crate::parser::pdfbox::PdfBox> = lines
        .iter()
        .map(|line| crate::parser::pdfbox::PdfBox {
            top: line.top + cumulative[line.page.saturating_sub(1)],
            bottom: line.bottom + cumulative[line.page.saturating_sub(1)],
            x0: line.x0,
            x1: line.x1,
            text: line.text.clone(),
            page_number: line.page,
            ..crate::parser::pdfbox::PdfBox::default()
        })
        .collect();

    let mean_height: Vec<f64> = (1..=page_count)
        .map(|page| median_of(&boxes, page, |b| b.height()))
        .collect();
    let mean_width: Vec<f64> = (1..=page_count)
        .map(|page| median_of(&boxes, page, |b| b.char_width()))
        .collect();

    crate::parser::pdfbox::concat_downward(&mut boxes);
    let english = is_english(&boxes);
    crate::parser::pdfbox::naive_vertical_merge(&mut boxes, &mean_height, &mean_width, english);

    boxes
        .iter()
        .map(|b| {
            format!(
                "{}{}",
                b.text,
                crate::parser::pdfbox::line_tag(b, ZOOM, &cumulative, &page_heights_px)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Median of a per-page box measurement, the statistic upstream stores as
/// `mean_height` / `mean_width` (`pdf_parser.py:1618-1619`).
fn median_of(
    boxes: &[crate::parser::pdfbox::PdfBox],
    page: usize,
    measure: impl Fn(&crate::parser::pdfbox::PdfBox) -> f64,
) -> f64 {
    let mut values: Vec<f64> = boxes
        .iter()
        .filter(|b| b.page_number == page)
        .map(&measure)
        .filter(|value| value.is_finite() && *value > 0.0)
        .collect();
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    values[values.len() / 2]
}

/// Upstream samples a page's characters and asks whether they contain a run of
/// 30+ Latin-ish characters (`pdf_parser.py:1585-1592`), then applies that flag
/// to the whole document. RayRAG reads every box instead of sampling, so the
/// answer is deterministic: a document counts as English when its text holds
/// such a run.
fn is_english(boxes: &[crate::parser::pdfbox::PdfBox]) -> bool {
    let mut run = 0_usize;
    for ch in boxes.iter().flat_map(|b| b.text.chars()) {
        if is_english_char(ch) {
            run += 1;
            if run >= 30 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn is_english_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            ' ' | ','
                | '/'
                | '¸'
                | ';'
                | ':'
                | '\''
                | '['
                | ']'
                | '('
                | ')'
                | '!'
                | '@'
                | '#'
                | '$'
                | '%'
                | '^'
                | '&'
                | '*'
                | '"'
                | '?'
                | '<'
                | '>'
                | '.'
                | '_'
                | '-'
                | '\n'
        )
}

/// Compatibility entry point returning no lines when extraction fails.
pub fn extract_positioned_lines(doc: &Document) -> Vec<PositionedLine> {
    try_extract_positioned_lines(doc).unwrap_or_else(|error| {
        tracing::warn!(%error, "PDF text extraction failed");
        Vec::new()
    })
}

/// Displayed page-box dimensions in PDF points, in page-number order.
///
/// RAGFlow's Mistral parser renders page images at 72 DPI (zoomin=1), so the
/// rendered pixel size equals this page box (with rotation applied). Exposing
/// the boxes lets position tags use the same coordinate space without pulling
/// a PDF renderer into the binary.
pub(crate) fn page_box_sizes(doc: &Document) -> Vec<(u32, f64, f64)> {
    let mut pages: Vec<(u32, lopdf::ObjectId)> = doc
        .get_pages()
        .iter()
        .map(|(number, id)| (*number, *id))
        .collect();
    pages.sort_by_key(|(number, _)| *number);
    let mut sizes = Vec::with_capacity(pages.len());
    for (number, page_id) in pages {
        let Some(geometry) = PageGeometry::of(doc, page_id) else {
            continue;
        };
        let rotation = match inherited(doc, page_id, b"Rotate") {
            Some(value) => value.as_i64().ok(),
            None => Some(0),
        };
        let Some(geometry) = rotation.and_then(|rotation| geometry.rotated(rotation)) else {
            continue;
        };
        sizes.push((number, geometry.width, geometry.height));
    }
    sizes
}

/// PDF page boxes keyed by 0-based page index, or an empty list when the
/// payload is not a loadable PDF. Shared by remote OCR parsers whose position
/// tags use the 72-DPI rendered page space.
pub(crate) fn pdf_page_sizes(data: &[u8]) -> Vec<Option<(f64, f64)>> {
    let document = match super::pdf_stream::load_document(data) {
        Ok(document) => document,
        Err(error) => {
            tracing::warn!(
                %error,
                "Could not load PDF page boxes; OCR positions will use provider coordinates"
            );
            return Vec::new();
        }
    };
    let sizes = page_box_sizes(&document);
    let Some(max_page) = sizes.iter().map(|(number, _, _)| *number).max() else {
        return Vec::new();
    };
    let mut output = vec![None; max_page as usize];
    for (number, width, height) in sizes {
        if number > 0 {
            output[(number - 1) as usize] = Some((width, height));
        }
    }
    output
}

/// One positioned pass: text lines plus the pages that paint raster content.
///
/// `image_pages` covers inline images and Image XObjects (including images
/// nested inside Form XObjects). A page that carries both a text layer and
/// raster content is handed to OCR for the remaining body when one is
/// configured; pages without text are reported separately by the caller.
pub(crate) struct PositionedExtraction {
    pub lines: Vec<PositionedLine>,
    pub image_pages: std::collections::BTreeSet<u32>,
    /// Top-down glyph rectangles (PDF points) for pages that also paint
    /// raster content, clipped to the active clip path. Hybrid OCR clips
    /// these already-extracted glyphs out of the rendered page image so the
    /// text layer is never read twice; pages without raster content keep an
    /// empty list.
    pub glyph_boxes: std::collections::BTreeMap<u32, Vec<BBox>>,
    /// Painted Image XObject regions (PDF points, top-left origin) per page,
    /// used by the built-in layout heuristics to identify figure regions.
    pub image_boxes: std::collections::BTreeMap<u32, Vec<BBox>>,
    /// Displayed page-box dimensions (width, height) in PDF points per page.
    pub page_sizes: std::collections::BTreeMap<u32, (f64, f64)>,
}

/// Extract every text line and record pages that paint images.
pub(crate) fn try_extract_positioned(doc: &Document) -> crate::Result<PositionedExtraction> {
    let cmap_dirs = super::pdf_render::ghostscript_cmap_dirs();
    try_extract_positioned_with_cmap_dirs(doc, &cmap_dirs)
}

/// Extract every text line, rejecting unreadable page streams before indexing.
pub fn try_extract_positioned_lines(doc: &Document) -> crate::Result<Vec<PositionedLine>> {
    Ok(try_extract_positioned(doc)?.lines)
}

fn try_extract_positioned_lines_with_cmap_dirs(
    doc: &Document,
    cmap_dirs: &[PathBuf],
) -> crate::Result<Vec<PositionedLine>> {
    Ok(try_extract_positioned_with_cmap_dirs(doc, cmap_dirs)?.lines)
}

fn try_extract_positioned_with_cmap_dirs(
    doc: &Document,
    cmap_dirs: &[PathBuf],
) -> crate::Result<PositionedExtraction> {
    let mut lines = Vec::new();
    let mut image_pages = std::collections::BTreeSet::new();
    let mut glyph_boxes = std::collections::BTreeMap::new();
    let mut image_boxes = std::collections::BTreeMap::new();
    let mut page_sizes = std::collections::BTreeMap::new();
    let resource_limit = super::pdf_stream::stream_limit_bytes();
    let mut remaining_text_bytes = resource_limit;
    let mut pages: Vec<(u32, lopdf::ObjectId)> = doc
        .get_pages()
        .iter()
        .map(|(number, id)| (*number, *id))
        .collect();
    pages.sort_by_key(|(number, _id)| *number);
    for (number, page_id) in pages {
        // Capped decode (see `pdf_stream`): an inflated page stream must not decide how
        // much memory this process uses.
        let (content, had_inline_image) = super::pdf_stream::page_content_limited(
            doc,
            page_id,
            super::pdf_stream::stream_limit_bytes(),
            &format!("PDF page {number} content"),
        )
        .and_then(|bytes| {
            let (stripped, had_inline_image) = super::pdf_inline::strip_inline_images(
                &bytes,
                &format!("PDF page {number} content"),
            )?;
            let content = lopdf::content::Content::decode(&stripped)
                .map_err(|error| anyhow::anyhow!("PDF page {number}: {error}"))?;
            Ok((content, had_inline_image))
        })
        .map_err(|error| anyhow::anyhow!(
            "PDF page {number} text extraction failed: {error}. Repair or export an unencrypted PDF and upload it again, or select a configured OCR document parser and reparse. PDF 页面提取失败，请修复并重新导出上传，或配置 OCR 解析客户端后重新解析。"
        ))?;
        let geometry = PageGeometry::of(doc, page_id).ok_or_else(|| {
            anyhow::anyhow!(
                "PDF page {number} has no valid CropBox or MediaBox geometry. Repair or export the PDF with a valid page box and upload it again. PDF 页面缺少有效的 CropBox/MediaBox，请修复页面尺寸后重新导出并上传。"
            )
        })?;
        let rotation = match inherited(doc, page_id, b"Rotate") {
            Some(value) => value.as_i64().ok(),
            None => Some(0),
        };
        let geometry = rotation.and_then(|rotation| geometry.rotated(rotation)).ok_or_else(|| {
            anyhow::anyhow!(
                "PDF page {number} has an invalid Rotate value. Use a multiple of 90 degrees, repair or export the PDF, and upload it again. PDF 页面旋转角度无效，请修复为 90 度的整数倍后重新导出上传。"
            )
        })?;
        let mut runs = Vec::new();
        let mut state = State {
            ctm: geometry.page_transform,
            ..State::default()
        };
        let resources = inherited(doc, page_id, b"Resources").and_then(|value| as_dict(doc, value));
        // Glyph boxes are only needed to clip OCR input on pages that paint
        // images. Inline images are already known; any XObject draw (`Do`) may
        // reach an Image XObject directly or through a Form, so collect for
        // those pages and keep only the image-bearing ones below.
        let collect_glyphs =
            had_inline_image || content.operations.iter().any(|operation| operation.operator == "Do");
        let mut interpreter = ContentInterpreter {
            doc,
            page_resources: resources,
            forms: Vec::new(),
            depth: 0,
            image_draw: false,
            image_boxes: Vec::new(),
            collect_glyphs,
            remaining_bytes: resource_limit,
            remaining_operations: 1_000_000,
            text_budget: PdfTextBudget {
                limit: resource_limit,
                font_mapping_bytes: resource_limit,
                run_bytes: resource_limit,
                output_bytes: &mut remaining_text_bytes,
                cmap_dirs,
            },
        };
        interpreter.walk(&content, resources, &mut state, &mut runs)
            .map_err(|error| anyhow::anyhow!(
                "PDF page {number} text extraction failed: {error}. Repair or export an unencrypted PDF with embedded fonts and upload it again, or select a configured OCR document parser and reparse. PDF 页面提取失败，请修复并嵌入字体重新导出上传，或配置 OCR 解析客户端后重新解析。"
            ))?;
        let page_paints_image = interpreter.image_draw || had_inline_image;
        if page_paints_image {
            image_pages.insert(number);
        }
        let device_image_boxes = std::mem::take(&mut interpreter.image_boxes);
        drop(interpreter);
        drop(state);
        drop(content);
        page_sizes.insert(number, (geometry.width, geometry.height));
        let projected_image_boxes: Vec<BBox> = device_image_boxes
            .into_iter()
            .filter_map(|[min_x, min_y, max_x, max_y]| {
                let bbox = BBox::new(
                    geometry.project_x(min_x),
                    geometry.project_x(max_x),
                    geometry.project_top(max_y),
                    geometry.project_top(min_y),
                );
                (bbox.is_finite() && bbox.x1 > bbox.x0 && bbox.bottom > bbox.top)
                    .then_some(bbox)
            })
            .collect();
        let image_metadata_bytes =
            projected_image_boxes.len() as u64 * std::mem::size_of::<BBox>() as u64;
        if !projected_image_boxes.is_empty() {
            image_boxes.insert(number, projected_image_boxes);
        }
        let raw_text_bytes = runs.iter().map(|run| run.text.len() as u64).sum::<u64>();
        let (page_lines, page_glyphs) = geometry.lines(number as usize, runs);
        let visible_text_bytes = page_lines
            .iter()
            .map(|line| line.text.len() as u64)
            .sum::<u64>();
        let glyph_bytes = if page_paints_image {
            page_glyphs.len() as u64 * std::mem::size_of::<BBox>() as u64
        } else {
            0
        };
        let metadata_bytes = page_lines
            .iter()
            .map(|line| {
                (line.text.capacity() - line.text.len()) as u64
                    + 2 * std::mem::size_of::<PositionedLine>() as u64
            })
            .sum::<u64>()
            .saturating_add(glyph_bytes);
        let cell_bytes = page_lines
            .iter()
            .map(|line| {
                line.cells
                    .iter()
                    .map(|cell| {
                        std::mem::size_of::<LineCell>() as u64 + cell.text.len() as u64
                    })
                    .sum::<u64>()
            })
            .sum::<u64>();
        let cost = metadata_bytes
            .saturating_add(cell_bytes)
            .saturating_add(image_metadata_bytes)
            .saturating_add(visible_text_bytes.saturating_sub(raw_text_bytes));
        remaining_text_bytes = remaining_text_bytes.checked_sub(cost).ok_or_else(|| anyhow::anyhow!("PDF page {number} position metadata exceeds the RAYRAG_PDF_STREAM_LIMIT_BYTES document budget. Split or export a smaller PDF and upload it again."))?;
        if page_paints_image && !page_glyphs.is_empty() {
            glyph_boxes.insert(number, page_glyphs);
        }
        lines.extend(page_lines);
    }
    Ok(PositionedExtraction {
        lines,
        image_pages,
        glyph_boxes,
        image_boxes,
        page_sizes,
    })
}

// ---------------------------------------------------------------------------
// geometry
// ---------------------------------------------------------------------------

/// 2-D affine transform in PDF order `[a b c d e f]`, row-vector convention:
/// `(x, y)` maps to `(a·x + c·y + e, b·x + d·y + f)`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Matrix {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Matrix {
    const IDENTITY: Matrix = Matrix {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Matrix {
        Matrix { a, b, c, d, e, f }
    }

    fn translate(tx: f64, ty: f64) -> Matrix {
        Matrix {
            e: tx,
            f: ty,
            ..Matrix::IDENTITY
        }
    }

    /// Row-vector composition: apply `self` first, then `other`.
    fn mul(self, other: Matrix) -> Matrix {
        Matrix {
            a: self.a * other.a + self.b * other.c,
            b: self.a * other.b + self.b * other.d,
            c: self.c * other.a + self.d * other.c,
            d: self.c * other.b + self.d * other.d,
            e: self.e * other.a + self.f * other.c + other.e,
            f: self.e * other.b + self.f * other.d + other.f,
        }
    }

    fn apply(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }
}

/// The page box, plus the projection from PDF user space (origin bottom-left)
/// to the top-down page-local points the position tags carry.
#[derive(Debug, Clone, Copy)]
struct PageGeometry {
    origin_x: f64,
    top_edge: f64,
    width: f64,
    page_transform: Matrix,
    /// Page height in points, for the cumulative heights `_line_tag` needs.
    height: f64,
}

impl PageGeometry {
    fn of(doc: &Document, page_id: lopdf::ObjectId) -> Option<Self> {
        let from_box = |key: &[u8]| {
            let rect = inherited(doc, page_id, key)?;
            let numbers = rect.as_array().ok()?;
            if numbers.len() != 4 {
                return None;
            }
            let values: [f64; 4] = std::array::from_fn(|index| {
                deref(doc, &numbers[index])
                    .and_then(as_number)
                    .unwrap_or(f64::NAN)
            });
            if !values.iter().all(|value| value.is_finite()) {
                return None;
            }
            // PDF rectangles may specify either pair of diagonally opposite corners.
            let [x0, y0, x1, y1] = values;
            let (left, right) = (x0.min(x1), x0.max(x1));
            let (bottom, top) = (y0.min(y1), y0.max(y1));
            if right == left || top == bottom {
                return None;
            }
            Some(PageGeometry {
                origin_x: left,
                top_edge: top,
                width: right - left,
                page_transform: Matrix::IDENTITY,
                height: top - bottom,
            })
        };
        from_box(b"CropBox").or_else(|| from_box(b"MediaBox"))
    }

    fn rotated(mut self, rotation: i64) -> Option<Self> {
        let left = self.origin_x;
        let right = left + self.width;
        let top = self.top_edge;
        let bottom = top - self.height;
        let rotation = rotation.rem_euclid(360);
        self.page_transform = match rotation {
            0 => return Some(self),
            90 => Matrix::new(0.0, -1.0, 1.0, 0.0, -bottom, right),
            180 => Matrix::new(-1.0, 0.0, 0.0, -1.0, right, top),
            270 => Matrix::new(0.0, 1.0, -1.0, 0.0, top, -left),
            _ => return None,
        };
        if rotation != 180 {
            std::mem::swap(&mut self.width, &mut self.height);
        }
        self.origin_x = 0.0;
        self.top_edge = self.height;
        Some(self)
    }

    fn project_x(&self, x: f64) -> f64 {
        x - self.origin_x
    }

    fn project_top(&self, y: f64) -> f64 {
        self.top_edge - y
    }

    /// Group runs into lines (baseline proximity, pdfplumber's few-point
    /// `y_tolerance`) and give each line its union box, top-down.
    fn lines(&self, page: usize, runs: Vec<Run>) -> (Vec<PositionedLine>, Vec<BBox>) {
        if runs.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut runs = runs;
        // Reading order is top-down: higher device y first, then left to right.
        runs.sort_by(|left, right| {
            right
                .baseline
                .partial_cmp(&left.baseline)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(
                    left.x0
                        .partial_cmp(&right.x0)
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
        });

        let mut lines = Vec::new();
        let mut glyphs = Vec::new();
        let mut current: Vec<Run> = Vec::new();
        for run in runs {
            let same_line = current.last().is_some_and(|last| {
                let tolerance = (last.size * 0.4).clamp(2.0, 6.0);
                (last.baseline - run.baseline).abs() <= tolerance
            });
            if !same_line
                && !current.is_empty()
                && let Some((line, line_glyphs)) =
                    self.merge_runs(page, std::mem::take(&mut current))
            {
                lines.push(line);
                glyphs.extend(line_glyphs);
            }
            current.push(run);
        }
        if let Some((line, line_glyphs)) = self.merge_runs(page, current) {
            lines.push(line);
            glyphs.extend(line_glyphs);
        }
        lines.retain(|line| !line.text.trim().is_empty());
        (lines, glyphs)
    }

    fn merge_runs(&self, page: usize, mut runs: Vec<Run>) -> Option<(PositionedLine, Vec<BBox>)> {
        if runs.is_empty() {
            return None;
        }
        runs.sort_by(|left, right| {
            left.x0
                .partial_cmp(&right.x0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut text = String::new();
        let mut previous_end: Option<(f64, f64)> = None;
        let mut cells: Vec<LineCell> = Vec::new();
        let mut current_cell: Option<(f64, f64, String)> = None;
        for run in &runs {
            let mut start_new_cell = false;
            let mut separate_value = false;
            if let Some((end, size)) = previous_end {
                let gap = run.x0 - end;
                let trimmed = run.text.trim_start();
                separate_value = gap > (size * 0.25).max(1.0) && !trimmed.is_empty();
                if separate_value && !text.ends_with(' ') {
                    text.push(' ');
                }
                // A gap wider than one em (and at least 8 pt) splits columns.
                start_new_cell = gap > (size * 1.0).max(8.0);
            }
            text.push_str(&run.text);
            if start_new_cell {
                if let Some((cell_x0, cell_x1, cell_text)) = current_cell.take() {
                    let cell_text = cell_text.trim();
                    if !cell_text.is_empty() {
                        cells.push(LineCell {
                            x0: cell_x0,
                            x1: cell_x1,
                            text: cell_text.to_owned(),
                        });
                    }
                }
            }
            match &mut current_cell {
                Some((_, cell_x1, cell_text)) => {
                    *cell_x1 = cell_x1.max(run.x1);
                    if separate_value && !cell_text.ends_with(' ') {
                        cell_text.push(' ');
                    }
                    cell_text.push_str(&run.text);
                }
                None => current_cell = Some((run.x0, run.x1, run.text.clone())),
            }
            previous_end = Some((run.x1, run.size));
        }
        if let Some((cell_x0, cell_x1, cell_text)) = current_cell {
            let cell_text = cell_text.trim();
            if !cell_text.is_empty() {
                cells.push(LineCell {
                    x0: cell_x0,
                    x1: cell_x1,
                    text: cell_text.to_owned(),
                });
            }
        }
        // Ordinary prose keeps one cell; drop the duplicate text to keep the
        // per-line metadata cost unchanged.
        if cells.len() <= 1 {
            cells.clear();
        }
        let text = text.trim().to_owned();
        if text.is_empty() {
            return None;
        }
        let x0 = runs.iter().fold(f64::INFINITY, |acc, run| acc.min(run.x0));
        let x1 = runs
            .iter()
            .fold(f64::NEG_INFINITY, |acc, run| acc.max(run.x1));
        let top = runs.iter().fold(f64::INFINITY, |acc, run| {
            acc.min(self.project_top(run.y_max))
        });
        let bottom = runs.iter().fold(f64::NEG_INFINITY, |acc, run| {
            acc.max(self.project_top(run.y_min))
        });
        let line = PositionedLine {
            page,
            x0: self.project_x(x0),
            x1: self.project_x(x1),
            top,
            bottom,
            text,
            page_height: self.height,
            cells,
        };
        let glyphs = runs
            .iter()
            .flat_map(|run| {
                run.glyph_boxes.iter().map(|[gx0, gx1, gy_min, gy_max]| {
                    BBox::new(
                        self.project_x(*gx0),
                        self.project_x(*gx1),
                        self.project_top(*gy_max),
                        self.project_top(*gy_min),
                    )
                })
            })
            .collect();
        Some((line, glyphs))
    }
}

// ---------------------------------------------------------------------------
// content stream interpretation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct TextState {
    font: Option<std::sync::Arc<FontMetrics>>,
    font_name: Option<String>,
    size: f64,
    char_spacing: f64,
    word_spacing: f64,
    horizontal_scale: f64,
    leading: f64,
    rise: f64,
}

#[derive(Debug, Clone)]
struct State {
    ctm: Matrix,
    text: TextState,
    tm: Matrix,
    tlm: Matrix,
    /// Active device-space clip, or `None` for an unbounded page.
    clip: Option<ClipRect>,
    /// Bounding box of the path being constructed, in device space.
    path: Option<ClipRect>,
    /// A `W`/`W*` clip operator is waiting for the next path-painting operator.
    pending_clip: bool,
}

impl Default for State {
    fn default() -> Self {
        State {
            ctm: Matrix::IDENTITY,
            text: TextState {
                horizontal_scale: 100.0,
                ..TextState::default()
            },
            tm: Matrix::IDENTITY,
            tlm: Matrix::IDENTITY,
            clip: None,
            path: None,
            pending_clip: false,
        }
    }
}

/// A positioned run of text, in device space, before line grouping.
#[derive(Debug, Clone)]
struct Run {
    text: String,
    x0: f64,
    x1: f64,
    /// Lowest device y of the run's box.
    y_min: f64,
    /// Highest device y of the run's box.
    y_max: f64,
    /// Device y of the baseline, for line grouping.
    baseline: f64,
    size: f64,
    /// Device-space glyph rectangles `[min_x, max_x, min_y, max_y]` clipped to
    /// the active clip path; empty unless the page paints raster content.
    glyph_boxes: Vec<[f64; 4]>,
}

fn as_number(object: &Object) -> Option<f64> {
    match object {
        Object::Integer(value) => Some(*value as f64),
        Object::Real(value) => Some(f64::from(*value)),
        _ => None,
    }
}

fn operand_number(operands: &[Object], index: usize) -> Option<f64> {
    operands.get(index).and_then(as_number)
}

fn operand_matrix(operands: &[Object]) -> Option<Matrix> {
    Some(Matrix::new(
        operand_number(operands, 0)?,
        operand_number(operands, 1)?,
        operand_number(operands, 2)?,
        operand_number(operands, 3)?,
        operand_number(operands, 4)?,
        operand_number(operands, 5)?,
    ))
}

/// Axis-aligned device-space clip rectangle (PDF points).
///
/// Clips share the device space of text run boxes, so Form `/BBox` clipping and
/// clipping paths (`W`/`W*` + a path-painting operator) use one intersection
/// test. Curved or rotated clip paths are represented by the bounding box of
/// their transformed points: that keeps more text than the exact path would,
/// never dropping text that a viewport would paint.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ClipRect {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl ClipRect {
    fn point(x: f64, y: f64) -> Self {
        ClipRect {
            min_x: x,
            min_y: y,
            max_x: x,
            max_y: y,
        }
    }

    fn add_point(&mut self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.min_x = self.min_x.min(x);
        self.min_y = self.min_y.min(y);
        self.max_x = self.max_x.max(x);
        self.max_y = self.max_y.max(y);
    }

    fn is_empty(self) -> bool {
        self.min_x >= self.max_x || self.min_y >= self.max_y
    }

    fn intersect(self, other: ClipRect) -> ClipRect {
        ClipRect {
            min_x: self.min_x.max(other.min_x),
            min_y: self.min_y.max(other.min_y),
            max_x: self.max_x.min(other.max_x),
            max_y: self.max_y.min(other.max_y),
        }
    }
}

fn intersect_clip(current: Option<ClipRect>, bounds: ClipRect) -> ClipRect {
    match current {
        Some(current) => current.intersect(bounds),
        None => bounds,
    }
}

fn add_path_point(path: &mut Option<ClipRect>, x: f64, y: f64) {
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    match path {
        Some(path) => path.add_point(x, y),
        None => *path = Some(ClipRect::point(x, y)),
    }
}

struct PdfTextBudget<'a> {
    limit: u64,
    font_mapping_bytes: u64,
    run_bytes: u64,
    output_bytes: &'a mut u64,
    /// Ghostscript/Adobe CMap resource directories; empty keeps built-in
    /// codespace fallbacks for predefined CMap names.
    cmap_dirs: &'a [PathBuf],
}

struct ContentInterpreter<'a> {
    doc: &'a Document,
    page_resources: Option<&'a Dictionary>,
    forms: Vec<lopdf::ObjectId>,
    depth: usize,
    /// Set when an Image XObject is painted on the page or inside a Form.
    image_draw: bool,
    /// Device-space bounding boxes of painted Image XObjects (PDF unit square
    /// transformed by the active CTM, clipped to the active clip path).
    image_boxes: Vec<[f64; 4]>,
    /// Collect per-glyph device-space rectangles for pages that may paint
    /// raster content (see [`PositionedExtraction::glyph_boxes`]).
    collect_glyphs: bool,
    remaining_bytes: u64,
    remaining_operations: usize,
    text_budget: PdfTextBudget<'a>,
}

impl ContentInterpreter<'_> {
    fn walk(
        &mut self,
        content: &lopdf::content::Content,
        resources: Option<&Dictionary>,
        state: &mut State,
        runs: &mut Vec<Run>,
    ) -> crate::Result<()> {
        let mut fonts = HashMap::new();
        let mut stack = Vec::new();
        for operation in &content.operations {
            self.remaining_operations =
                self.remaining_operations.checked_sub(1).ok_or_else(|| {
                    anyhow::anyhow!("PDF Form expansion exceeds the page operation limit")
                })?;
            if operation.operator != "Do" {
                apply_operation(
                    self.doc,
                    resources,
                    &mut fonts,
                    &mut stack,
                    state,
                    runs,
                    operation,
                    &mut self.text_budget,
                    self.collect_glyphs,
                )?;
                continue;
            }
            let name = operation
                .operands
                .first()
                .and_then(|value| value.as_name().ok())
                .ok_or_else(|| anyhow::anyhow!("PDF Do operation has no XObject name"))?;
            self.draw_form(name, resources, state, runs)
                .map_err(|error| {
                    anyhow::anyhow!("XObject {}: {error}", String::from_utf8_lossy(name))
                })?;
        }
        Ok(())
    }

    fn draw_form(
        &mut self,
        name: &[u8],
        resources: Option<&Dictionary>,
        state: &State,
        runs: &mut Vec<Run>,
    ) -> crate::Result<()> {
        let objects = resources
            .and_then(|resources| dict_entry(self.doc, resources, b"XObject"))
            .ok_or_else(|| anyhow::anyhow!("PDF XObject resources are missing"))?;
        let object = objects.get(name)?;
        let stream = deref(self.doc, object)
            .ok_or_else(|| anyhow::anyhow!("PDF XObject reference cannot be resolved"))?
            .as_stream()?;
        let subtype = stream.dict.get(b"Subtype")?.as_name()?;
        if subtype == b"Image" {
            self.image_draw = true;
            let mut bounds: Option<ClipRect> = None;
            for (x, y) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let (device_x, device_y) = state.ctm.apply(x, y);
                add_path_point(&mut bounds, device_x, device_y);
            }
            if let Some(mut box_bounds) = bounds {
                if let Some(clip) = state.clip {
                    box_bounds = box_bounds.intersect(clip);
                }
                if !box_bounds.is_empty()
                    && self.image_boxes.len() < MAX_IMAGE_BOXES_PER_PAGE
                {
                    self.image_boxes.push([
                        box_bounds.min_x,
                        box_bounds.min_y,
                        box_bounds.max_x,
                        box_bounds.max_y,
                    ]);
                }
            }
            return Ok(());
        }
        if subtype != b"Form" {
            return Ok(());
        }
        let id = object.as_reference().ok();
        if id.is_some_and(|id| self.forms.contains(&id)) {
            anyhow::bail!("PDF Form has a cyclic XObject reference");
        }
        if self.depth >= 32 {
            anyhow::bail!("PDF Form nesting exceeds 32 levels");
        }
        let bytes = super::pdf_stream::plain_content_limited_in(
            self.doc,
            stream,
            self.remaining_bytes,
            "PDF Form content",
        )?;
        self.remaining_bytes -= bytes.len() as u64;
        let (stripped, had_inline_image) =
            super::pdf_inline::strip_inline_images(&bytes, "PDF Form content")?;
        if had_inline_image {
            self.image_draw = true;
        }
        let content = lopdf::content::Content::decode(&stripped)?;
        drop(stripped);
        drop(bytes);
        let form_resources = match stream.dict.get(b"Resources") {
            Ok(value) => Some(
                as_dict(self.doc, value)
                    .ok_or_else(|| anyhow::anyhow!("PDF Form Resources is not a dictionary"))?,
            ),
            Err(_) => self.page_resources,
        };
        let mut form_state = state.clone();
        if let Ok(value) = stream.dict.get(b"Matrix") {
            let values = deref(self.doc, value)
                .ok_or_else(|| anyhow::anyhow!("PDF Form Matrix reference cannot be resolved"))?
                .as_array()?;
            if values.len() != 6 {
                anyhow::bail!("PDF Form Matrix must contain six numbers");
            }
            let matrix = operand_matrix(values)
                .ok_or_else(|| anyhow::anyhow!("PDF Form Matrix must contain six numbers"))?;
            form_state.ctm = matrix.mul(form_state.ctm);
        }
        // A Form's content is clipped to its `/BBox` (transformed by `/Matrix`
        // and the current CTM) for the duration of the Form invocation.
        if let Ok(value) = stream.dict.get(b"BBox") {
            let values = deref(self.doc, value)
                .ok_or_else(|| anyhow::anyhow!("PDF Form BBox reference cannot be resolved"))?
                .as_array()?;
            if values.len() != 4 {
                anyhow::bail!("PDF Form BBox must contain four numbers");
            }
            let numbers: Vec<f64> = values
                .iter()
                .map(|value| deref(self.doc, value).and_then(as_number))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| anyhow::anyhow!("PDF Form BBox must contain four numbers"))?;
            if !numbers.iter().all(|value| value.is_finite()) {
                anyhow::bail!("PDF Form BBox must contain four numbers");
            }
            let [x0, y0, x1, y1] = [numbers[0], numbers[1], numbers[2], numbers[3]];
            let (left, right) = (x0.min(x1), x0.max(x1));
            let (bottom, top) = (y0.min(y1), y0.max(y1));
            let mut bounds: Option<ClipRect> = None;
            for (x, y) in [
                (left, bottom),
                (right, bottom),
                (right, top),
                (left, top),
            ] {
                let (device_x, device_y) = form_state.ctm.apply(x, y);
                add_path_point(&mut bounds, device_x, device_y);
            }
            if let Some(bounds) = bounds {
                form_state.clip = Some(intersect_clip(form_state.clip, bounds));
            }
        }
        // Form execution implicitly saves and restores the caller's graphics state.
        if let Some(id) = id {
            self.forms.push(id);
        }
        self.depth += 1;
        let result = self.walk(&content, form_resources, &mut form_state, runs);
        self.depth -= 1;
        if id.is_some() {
            self.forms.pop();
        }
        result
    }
}

fn apply_operation(
    doc: &Document,
    resources: Option<&Dictionary>,
    fonts: &mut HashMap<Vec<u8>, std::sync::Arc<FontMetrics>>,
    stack: &mut Vec<State>,
    state: &mut State,
    runs: &mut Vec<Run>,
    operation: &lopdf::content::Operation,
    budget: &mut PdfTextBudget<'_>,
    collect_glyphs: bool,
) -> crate::Result<()> {
    let operands = &operation.operands;
    match operation.operator.as_str() {
        // `q`/`Q` save and restore the whole graphics state, text state included.
        "q" => stack.push(state.clone()),
        "Q" => {
            if let Some(previous) = stack.pop() {
                *state = previous;
            }
        }
        "cm" => {
            if let Some(matrix) = operand_matrix(operands) {
                state.ctm = matrix.mul(state.ctm);
            }
        }
        // Path construction: the bounding box of every transformed point is
        // enough for conservative clip handling (`re` rectangles stay exact).
        "m" | "l" => {
            if let (Some(x), Some(y)) = (operand_number(operands, 0), operand_number(operands, 1))
            {
                let (device_x, device_y) = state.ctm.apply(x, y);
                add_path_point(&mut state.path, device_x, device_y);
            }
        }
        "c" => {
            for pair in [(0, 1), (2, 3), (4, 5)] {
                if let (Some(x), Some(y)) = (
                    operand_number(operands, pair.0),
                    operand_number(operands, pair.1),
                ) {
                    let (device_x, device_y) = state.ctm.apply(x, y);
                    add_path_point(&mut state.path, device_x, device_y);
                }
            }
        }
        "v" | "y" => {
            for pair in [(0, 1), (2, 3)] {
                if let (Some(x), Some(y)) = (
                    operand_number(operands, pair.0),
                    operand_number(operands, pair.1),
                ) {
                    let (device_x, device_y) = state.ctm.apply(x, y);
                    add_path_point(&mut state.path, device_x, device_y);
                }
            }
        }
        "re" => {
            if let (Some(x), Some(y), Some(width), Some(height)) = (
                operand_number(operands, 0),
                operand_number(operands, 1),
                operand_number(operands, 2),
                operand_number(operands, 3),
            ) {
                for (corner_x, corner_y) in [
                    (x, y),
                    (x + width, y),
                    (x + width, y + height),
                    (x, y + height),
                ] {
                    let (device_x, device_y) = state.ctm.apply(corner_x, corner_y);
                    add_path_point(&mut state.path, device_x, device_y);
                }
            }
        }
        "h" => {}
        "W" | "W*" => {
            if state.path.is_some() {
                state.pending_clip = true;
            }
        }
        "n" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
            if state.pending_clip
                && let Some(path) = state.path
            {
                state.clip = Some(intersect_clip(state.clip, path));
            }
            state.pending_clip = false;
            state.path = None;
        }
        "BT" => {
            state.tm = Matrix::IDENTITY;
            state.tlm = Matrix::IDENTITY;
        }
        "ET" => {}
        "gs" => {
            let name = operands
                .first()
                .and_then(|value| value.as_name().ok())
                .ok_or_else(|| anyhow::anyhow!("PDF gs operation has no ExtGState name"))?;
            let graphics = resources
                .and_then(|resources| dict_entry(doc, resources, b"ExtGState"))
                .and_then(|states| states.get(name).ok())
                .and_then(|value| as_dict(doc, value))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "PDF ExtGState {} is missing or invalid",
                        String::from_utf8_lossy(name)
                    )
                })?;
            if let Ok(value) = graphics.get(b"Font") {
                let value = deref(doc, value).ok_or_else(|| {
                    anyhow::anyhow!("PDF ExtGState Font reference cannot be resolved")
                })?;
                if !matches!(value, Object::Null) {
                    let values = value.as_array().map_err(|_| {
                        anyhow::anyhow!("PDF ExtGState Font must be a font and size array")
                    })?;
                    anyhow::ensure!(
                        values.len() == 2,
                        "PDF ExtGState Font must contain a font and size"
                    );
                    let font = as_dict(doc, &values[0]).ok_or_else(|| {
                        anyhow::anyhow!("PDF ExtGState Font is not a font dictionary")
                    })?;
                    let size = deref(doc, &values[1])
                        .and_then(as_number)
                        .filter(|size| size.is_finite())
                        .ok_or_else(|| anyhow::anyhow!("PDF ExtGState Font size is invalid"))?;
                    state.text.font = Some(std::sync::Arc::new(
                        font_metrics(doc, font, budget).map_err(|error| {
                            anyhow::anyhow!(
                                "ExtGState {} font: {error}",
                                String::from_utf8_lossy(name)
                            )
                        })?,
                    ));
                    state.text.size = size;
                }
            }
        }
        "Tf" => {
            let name = operands
                .first()
                .and_then(|value| value.as_name().ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("PDF Tf operation has no valid font resource name")
                })?;
            let font = resource_font(doc, resources, fonts, name, budget)?;
            let size = operand_number(operands, 1)
                .filter(|size| size.is_finite())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "PDF font {} has an invalid Tf size",
                        String::from_utf8_lossy(name)
                    )
                })?;
            state.text.font = Some(font);
            state.text.font_name = Some(String::from_utf8_lossy(name).into_owned());
            state.text.size = size;
        }
        "Tc" => {
            if let Some(value) = operand_number(operands, 0) {
                state.text.char_spacing = value;
            }
        }
        "Tw" => {
            if let Some(value) = operand_number(operands, 0) {
                state.text.word_spacing = value;
            }
        }
        "Tz" => {
            if let Some(value) = operand_number(operands, 0) {
                state.text.horizontal_scale = value;
            }
        }
        "TL" => {
            if let Some(value) = operand_number(operands, 0) {
                state.text.leading = value;
            }
        }
        "Ts" => {
            if let Some(value) = operand_number(operands, 0) {
                state.text.rise = value;
            }
        }
        "Td" => {
            if let (Some(tx), Some(ty)) = (operand_number(operands, 0), operand_number(operands, 1))
            {
                state.tlm = Matrix::translate(tx, ty).mul(state.tlm);
                state.tm = state.tlm;
            }
        }
        "TD" => {
            if let (Some(tx), Some(ty)) = (operand_number(operands, 0), operand_number(operands, 1))
            {
                state.text.leading = -ty;
                state.tlm = Matrix::translate(tx, ty).mul(state.tlm);
                state.tm = state.tlm;
            }
        }
        "Tm" => {
            if let Some(matrix) = operand_matrix(operands) {
                state.tm = matrix;
                state.tlm = matrix;
            }
        }
        "T*" => {
            let leading = state.text.leading;
            state.tlm = Matrix::translate(0.0, -leading).mul(state.tlm);
            state.tm = state.tlm;
        }
        "Tj" => {
            if let Some(Object::String(bytes, _)) = operands.first() {
                show_text(state, runs, bytes, budget, collect_glyphs)?;
            }
        }
        "'" | "\"" => {
            let text_index = if operation.operator.as_str() == "\"" {
                if let Some(word_spacing) = operand_number(operands, 0) {
                    state.text.word_spacing = word_spacing;
                }
                if let Some(char_spacing) = operand_number(operands, 1) {
                    state.text.char_spacing = char_spacing;
                }
                2
            } else {
                0
            };
            let leading = state.text.leading;
            state.tlm = Matrix::translate(0.0, -leading).mul(state.tlm);
            state.tm = state.tlm;
            if let Some(Object::String(bytes, _)) = operands.get(text_index) {
                show_text(state, runs, bytes, budget, collect_glyphs)?;
            }
        }
        "TJ" => {
            if let Some(Object::Array(items)) = operands.first() {
                for item in items {
                    match item {
                        Object::String(bytes, _) => {
                            show_text(state, runs, bytes, budget, collect_glyphs)?
                        }
                        other => {
                            if let Some(adjustment) = as_number(other) {
                                let shift = -adjustment / 1000.0
                                    * state.text.size
                                    * state.text.horizontal_scale
                                    / 100.0;
                                state.tm = Matrix::translate(shift, 0.0).mul(state.tm);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn show_text(
    state: &mut State,
    runs: &mut Vec<Run>,
    bytes: &[u8],
    budget: &mut PdfTextBudget<'_>,
    collect_glyphs: bool,
) -> crate::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let font = state.text.font.as_ref().ok_or_else(|| {
        anyhow::anyhow!("PDF text operation has no selected font (Tf or ExtGState Font)")
    })?;
    let size = state.text.size;
    let codes = font.codes(bytes).map_err(|error| {
        anyhow::anyhow!(
            "PDF font {}: {error}",
            state.text.font_name.as_deref().unwrap_or("(unknown)")
        )
    })?;
    if codes.is_empty() {
        return Ok(());
    }
    // The text rendering matrix is `Tfs × Tm × CTM`; every coordinate below is
    // already in text space (multiples of the font size), so applying
    // `Tm × CTM` to them is equivalent.
    let rise = state.text.rise;
    let matrix = state.tm.mul(state.ctm);
    let (ascent, descent) = (font.ascent * size, font.descent.abs() * size);
    let clipping = state.clip;
    let mut advance = 0.0_f64;
    let mut glyph_boxes: Vec<[f64; 4]> = Vec::new();
    // Kept codes when a clip path removes individual glyphs from the run.
    // Empty (and unused) while no clip is active.
    let mut kept_codes: Vec<DecodedCode> = Vec::new();
    let mut visible_bounds: Option<[f64; 4]> = None;
    for code in &codes {
        let step = font.advance(*code, size, &state.text);
        anyhow::ensure!(step.is_finite(), "PDF font advance is not finite");
        let next = advance + step;
        anyhow::ensure!(next.is_finite(), "PDF font advance is not finite");
        if clipping.is_none() && !collect_glyphs {
            advance = next;
            continue;
        }
        let glyph_box = glyph_device_box(&matrix, advance, next, rise, ascent, descent)?;
        advance = next;
        match clipping {
            Some(clip) => {
                // Clip at glyph granularity: glyphs outside the clip path are
                // not painted by the viewer and must not be emitted as text or
                // masked out of a hybrid page's OCR input.
                let Some(clipped) = clip_glyph_box(glyph_box, clip) else {
                    continue;
                };
                kept_codes.push(*code);
                if collect_glyphs {
                    glyph_boxes.push(clipped);
                }
                visible_bounds = Some(match visible_bounds {
                    Some(current) => [
                        current[0].min(clipped[0]),
                        current[1].max(clipped[1]),
                        current[2].min(clipped[2]),
                        current[3].max(clipped[3]),
                    ],
                    None => clipped,
                });
            }
            None => {
                if collect_glyphs {
                    glyph_boxes.push(glyph_box);
                }
            }
        }
    }
    let decode_codes: &[DecodedCode] = if clipping.is_some() {
        &kept_codes
    } else {
        &codes
    };
    let text = if decode_codes.is_empty() {
        String::new()
    } else {
        font.decode(decode_codes, &mut *budget.output_bytes)?
    };
    if text.is_empty() {
        state.tm = Matrix::translate(advance, 0.0).mul(state.tm);
        return Ok(());
    }
    let (start_x, start_y) = matrix.apply(0.0, rise);
    let (min_x, max_x, min_y, max_y) = match (clipping, visible_bounds) {
        (Some(_), Some(visible)) => (visible[0], visible[1], visible[2], visible[3]),
        _ => {
            let (end_x, end_y) = matrix.apply(advance, rise);
            let corners = [
                matrix.apply(0.0, rise + ascent),
                matrix.apply(advance, rise + ascent),
                matrix.apply(0.0, rise - descent),
                matrix.apply(advance, rise - descent),
            ];
            let min_x = corners
                .iter()
                .fold(start_x.min(end_x), |acc, (x, _)| acc.min(*x));
            let max_x = corners
                .iter()
                .fold(start_x.max(end_x), |acc, (x, _)| acc.max(*x));
            let min_y = corners
                .iter()
                .fold(start_y.min(end_y), |acc, (_, y)| acc.min(*y));
            let max_y = corners
                .iter()
                .fold(start_y.max(end_y), |acc, (_, y)| acc.max(*y));
            (min_x, max_x, min_y, max_y)
        }
    };
    anyhow::ensure!(
        [min_x, max_x, min_y, max_y, start_y, size]
            .iter()
            .all(|value| value.is_finite()),
        "PDF font metrics or text transform produced non-finite coordinates"
    );
    let glyph_cost = if collect_glyphs {
        glyph_boxes.capacity() as u64 * std::mem::size_of::<[f64; 4]>() as u64
    } else {
        0
    };
    let run_cost =
        text.capacity() as u64 + 2 * std::mem::size_of::<Run>() as u64 + glyph_cost;
    budget.run_bytes = budget.run_bytes.checked_sub(run_cost).ok_or_else(|| {
        anyhow::anyhow!("PDF positioned text exceeds the RAYRAG_PDF_STREAM_LIMIT_BYTES page budget")
    })?;
    runs.push(Run {
        text,
        x0: min_x,
        x1: max_x,
        y_min: min_y,
        y_max: max_y,
        baseline: start_y,
        size,
        glyph_boxes,
    });
    // Advance the text matrix by the run width, in text-space units.
    state.tm = Matrix::translate(advance, 0.0).mul(state.tm);
    Ok(())
}

/// Axis-aligned device-space box of one glyph: the text-space rectangle
/// `x0..x1 × (rise - descent)..(rise + ascent)` mapped through `Tm × CTM`.
fn glyph_device_box(
    matrix: &Matrix,
    x0: f64,
    x1: f64,
    rise: f64,
    ascent: f64,
    descent: f64,
) -> crate::Result<[f64; 4]> {
    let corners = [
        matrix.apply(x0, rise + ascent),
        matrix.apply(x1, rise + ascent),
        matrix.apply(x0, rise - descent),
        matrix.apply(x1, rise - descent),
    ];
    anyhow::ensure!(
        corners
            .iter()
            .all(|(x, y)| x.is_finite() && y.is_finite()),
        "PDF font metrics or text transform produced non-finite coordinates"
    );
    let min_x = corners.iter().fold(f64::INFINITY, |acc, (x, _)| acc.min(*x));
    let max_x = corners
        .iter()
        .fold(f64::NEG_INFINITY, |acc, (x, _)| acc.max(*x));
    let min_y = corners.iter().fold(f64::INFINITY, |acc, (_, y)| acc.min(*y));
    let max_y = corners
        .iter()
        .fold(f64::NEG_INFINITY, |acc, (_, y)| acc.max(*y));
    Ok([min_x, max_x, min_y, max_y])
}

/// Intersect a glyph box with the active clip rectangle. Degenerate glyph
/// boxes (zero-advance marks) are kept when their point lies inside the clip;
/// any other box touching only the clip boundary is dropped.
fn clip_glyph_box(bbox: [f64; 4], clip: ClipRect) -> Option<[f64; 4]> {
    if clip.is_empty() {
        return None;
    }
    let [min_x, max_x, min_y, max_y] = bbox;
    let clipped_min_x = min_x.max(clip.min_x);
    let clipped_max_x = max_x.min(clip.max_x);
    let clipped_min_y = min_y.max(clip.min_y);
    let clipped_max_y = max_y.min(clip.max_y);
    if clipped_min_x > clipped_max_x || clipped_min_y > clipped_max_y {
        return None;
    }
    let box_has_area = max_x > min_x && max_y > min_y;
    if box_has_area && (clipped_min_x == clipped_max_x || clipped_min_y == clipped_max_y) {
        return None;
    }
    Some([clipped_min_x, clipped_max_x, clipped_min_y, clipped_max_y])
}

// ---------------------------------------------------------------------------
// fonts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct FontMetrics {
    widths: HashMap<u16, f64>,
    default_width: f64,
    two_byte: bool,
    to_unicode: HashMap<CMapCode, String>,
    /// Character-code segmentation for composite fonts; empty falls back to
    /// the historical two-byte Identity split.
    codespaces: Vec<CodeSpaceRange>,
    /// Code-to-CID overrides from an embedded Type0 `/Encoding` CMap.
    encoding_cids: HashMap<CMapCode, u16>,
    explicit_simple_encoding: bool,
    fallback_encoding: HashMap<CMapCode, String>,
    fallback_encoding_error: Option<String>,
    /// Predefined Unicode CMap shape (`Uni*-UTF16/UTF8/UTF32-*`) used when a
    /// Type0 font has no `/ToUnicode`.
    unicode_encoding: Option<UnicodeCmapKind>,
    /// CID-to-Unicode from an Adobe `-UCS2` resource for fonts without
    /// `/ToUnicode`; widths and `/W` stay keyed by CID.
    cid_unicode: HashMap<u16, String>,
    /// True when the Type0 `/Encoding` passes codes through as CIDs
    /// (`Identity-H` or an absent Encoding entry).
    identity_cids: bool,
    ascent: f64,
    descent: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecodedCode {
    code: CMapCode,
    /// Resolved CID for composite fonts; widths and `/W` are keyed by CID.
    cid: Option<u16>,
}

impl FontMetrics {
    fn decoded_code(&self, code: CMapCode) -> DecodedCode {
        let cid = if self.two_byte {
            self.encoding_cids
                .get(&code)
                .copied()
                .or_else(|| u16::try_from(code.value).ok())
        } else {
            None
        };
        DecodedCode { code, cid }
    }

    /// CID that actually came from the font's `/Encoding` CMap (or an identity
    /// encoding), without `decoded_code`'s raw-value guess used for widths.
    fn resolved_cid(&self, code: CMapCode) -> Option<u16> {
        if !self.two_byte {
            return None;
        }
        if let Some(cid) = self.encoding_cids.get(&code) {
            return Some(*cid);
        }
        if self.encoding_cids.is_empty() && self.identity_cids {
            return u16::try_from(code.value).ok();
        }
        None
    }

    /// Split a PDF string into character codes: two bytes per code for CID
    /// fonts (`Type0`), one otherwise. Mixed-width fonts split the string
    /// through the CMap's codespace ranges (shortest matching width first,
    /// rectangular per-byte bounds).
    fn codes(&self, bytes: &[u8]) -> crate::Result<Vec<DecodedCode>> {
        if !self.two_byte {
            return Ok(bytes
                .iter()
                .map(|byte| self.decoded_code(CMapCode::single(u16::from(*byte))))
                .collect());
        }
        if self.codespaces.is_empty() {
            anyhow::ensure!(
                bytes.len().is_multiple_of(2),
                "PDF text contains an incomplete two-byte font code"
            );
            return Ok(bytes
                .chunks_exact(2)
                .map(|pair| {
                    self.decoded_code(CMapCode {
                        width: 2,
                        value: u32::from(u16::from_be_bytes([pair[0], pair[1]])),
                    })
                })
                .collect());
        }
        let mut codes = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let remaining = &bytes[offset..];
            let mut matched = None;
            for width in 1..=CMAP_CODE_MAX_BYTES {
                if remaining.len() < width {
                    break;
                }
                if self
                    .codespaces
                    .iter()
                    .any(|range| usize::from(range.width) == width && range.matches(remaining))
                {
                    matched = Some(CMapCode {
                        width: width as u8,
                        value: remaining[..width]
                            .iter()
                            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte)),
                    });
                    break;
                }
            }
            let Some(code) = matched else {
                anyhow::bail!(
                    "PDF text bytes at offset {offset} do not match any font codespace range"
                );
            };
            codes.push(self.decoded_code(code));
            offset += usize::from(code.width);
        }
        Ok(codes)
    }

    fn decode(&self, codes: &[DecodedCode], remaining: &mut u64) -> crate::Result<String> {
        if self.to_unicode.is_empty()
            && self.two_byte
            && self.cid_unicode.is_empty()
            && let Some(kind) = self.unicode_encoding
        {
            return self.decode_unicode_codes(codes, kind, remaining);
        }
        let mut text = String::new();
        if self.to_unicode.is_empty()
            && self.two_byte
            && self.cid_unicode.is_empty()
            && codes.iter().all(|code| code.code.width == 2)
        {
            for character in char::decode_utf16(codes.iter().map(|code| code.code.value as u16)) {
                let mut buffer = [0; 4];
                let character = character.unwrap_or('\u{fffd}');
                append_pdf_text(&mut text, character.encode_utf8(&mut buffer), remaining)?;
            }
        } else {
            for decoded in codes {
                let code = decoded.code;
                if let Some(mapped) = self
                    .to_unicode
                    .get(&code)
                    .or_else(|| self.fallback_encoding.get(&code))
                {
                    append_pdf_text(&mut text, mapped, remaining)?;
                } else if let Some(mapped) = self
                    .resolved_cid(code)
                    .and_then(|cid| self.cid_unicode.get(&cid))
                {
                    append_pdf_text(&mut text, mapped, remaining)?;
                } else if let Some(error) = &self.fallback_encoding_error {
                    anyhow::bail!(
                        "PDF font fallback Encoding is required for character code {}: {error}",
                        code.value
                    );
                } else if self.explicit_simple_encoding {
                    anyhow::bail!(
                        "PDF font Encoding has no Unicode mapping for character code {}",
                        code.value
                    );
                } else if self.to_unicode.is_empty() {
                    if self.two_byte {
                        append_pdf_text(
                            &mut text,
                            &fallback_char(code.value, true),
                            remaining,
                        )?;
                    } else {
                        let mut buffer = [0; 4];
                        append_pdf_text(
                            &mut text,
                            win_ansi_char(code.value as u8).encode_utf8(&mut buffer),
                            remaining,
                        )?;
                    }
                } else {
                    append_pdf_text(
                        &mut text,
                        &fallback_char(code.value, self.two_byte),
                        remaining,
                    )?;
                }
            }
        }
        Ok(text)
    }

    /// Decode codes that a predefined `Uni*-UTF16/UTF8/UTF32-*` CMap already
    /// carries as Unicode. UCS2 CMaps keep the existing UTF-16 code-unit path.
    fn decode_unicode_codes(
        &self,
        codes: &[DecodedCode],
        kind: UnicodeCmapKind,
        remaining: &mut u64,
    ) -> crate::Result<String> {
        let mut text = String::new();
        match kind {
            UnicodeCmapKind::Utf16 => {
                let mut units: Vec<u16> = Vec::with_capacity(codes.len());
                for decoded in codes {
                    let code = decoded.code;
                    match code.width {
                        2 => units.push(code.value as u16),
                        4 => {
                            // Adobe UTF-16 CMaps encode a surrogate pair as one
                            // four-byte code (`<D800DC00>` style codespace).
                            let high = (code.value >> 16) as u16;
                            let low = code.value as u16;
                            if (0xd800..=0xdbff).contains(&high)
                                && (0xdc00..=0xdfff).contains(&low)
                            {
                                units.push(high);
                                units.push(low);
                            } else {
                                append_pdf_text(
                                    &mut text,
                                    &fallback_char(code.value, true),
                                    remaining,
                                )?;
                            }
                        }
                        _ => append_pdf_text(
                            &mut text,
                            &fallback_char(code.value, true),
                            remaining,
                        )?,
                    }
                }
                if !units.is_empty() {
                    for character in char::decode_utf16(units) {
                        let character = character.unwrap_or('\u{fffd}');
                        let mut buffer = [0u8; 4];
                        append_pdf_text(&mut text, character.encode_utf8(&mut buffer), remaining)?;
                    }
                }
            }
            UnicodeCmapKind::Utf8 => {
                let mut bytes: Vec<u8> = Vec::with_capacity(codes.len() * 2);
                for decoded in codes {
                    let code = decoded.code;
                    let width = usize::from(code.width);
                    if (1..=CMAP_CODE_MAX_BYTES).contains(&width) {
                        let encoded = code.value.to_be_bytes();
                        bytes.extend_from_slice(&encoded[CMAP_CODE_MAX_BYTES - width..]);
                    }
                }
                let mut rest: &[u8] = &bytes;
                while !rest.is_empty() {
                    match std::str::from_utf8(rest) {
                        Ok(valid) => {
                            append_unicode_text(&mut text, valid, remaining)?;
                            break;
                        }
                        Err(error) => {
                            let valid = &rest[..error.valid_up_to()];
                            if let Ok(valid) = std::str::from_utf8(valid) {
                                append_unicode_text(&mut text, valid, remaining)?;
                            }
                            let skip = error.error_len().unwrap_or(rest.len()).max(1);
                            rest = &rest[(error.valid_up_to() + skip).min(rest.len())..];
                        }
                    }
                }
            }
            UnicodeCmapKind::Utf32 => {
                for decoded in codes {
                    let code = decoded.code;
                    let mapped = (code.width == 4)
                        .then(|| char::from_u32(code.value))
                        .flatten()
                        .map(String::from);
                    match mapped {
                        Some(value) => append_unicode_text(&mut text, &value, remaining)?,
                        None => append_pdf_text(
                            &mut text,
                            &fallback_char(code.value, true),
                            remaining,
                        )?,
                    }
                }
            }
        }
        Ok(text)
    }

    /// Advance in text space (the units the text matrix moves in).
    fn advance(&self, decoded: DecodedCode, size: f64, state: &TextState) -> f64 {
        let width = if self.two_byte {
            decoded
                .cid
                .and_then(|cid| self.widths.get(&cid))
                .copied()
                .unwrap_or(self.default_width)
        } else {
            self.widths
                .get(&(decoded.code.value as u16))
                .copied()
                .unwrap_or(self.default_width)
        } / 1000.0;
        let word_spacing = if decoded.code.width == 1 && decoded.code.value == 32 {
            state.word_spacing
        } else {
            0.0
        };
        (width * size + state.char_spacing + word_spacing) * state.horizontal_scale / 100.0
    }
}

fn append_pdf_text(text: &mut String, value: &str, remaining: &mut u64) -> crate::Result<()> {
    *remaining = remaining.checked_sub(value.len() as u64).ok_or_else(|| {
        anyhow::anyhow!(
            "PDF extracted text exceeds the RAYRAG_PDF_STREAM_LIMIT_BYTES document budget"
        )
    })?;
    text.push_str(value);
    Ok(())
}

/// Append visible Unicode text, dropping control characters the way the
/// single-code fallback does.
fn append_unicode_text(text: &mut String, value: &str, remaining: &mut u64) -> crate::Result<()> {
    for character in value.chars() {
        if character.is_control() {
            continue;
        }
        let mut buffer = [0u8; 4];
        append_pdf_text(text, character.encode_utf8(&mut buffer), remaining)?;
    }
    Ok(())
}

fn fallback_char(code: u32, two_byte: bool) -> String {
    if two_byte {
        char::from_u32(code)
            .filter(|value| !value.is_control())
            .map(String::from)
            .unwrap_or_default()
    } else {
        win_ansi_char(code as u8).to_string()
    }
}

/// WinAnsi's printable range — the encoding behind virtually every Latin PDF
/// font. Control codes come out as spaces so they do not glue words together.
fn win_ansi_char(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    match byte {
        0x00..=0x1f => ' ',
        0x20..=0x7e => byte as char,
        0x80..=0x9f => HIGH[usize::from(byte - 0x80)],
        _ => byte as char,
    }
}

fn resource_font(
    doc: &Document,
    resources: Option<&Dictionary>,
    fonts: &mut HashMap<Vec<u8>, std::sync::Arc<FontMetrics>>,
    name: &[u8],
    budget: &mut PdfTextBudget<'_>,
) -> crate::Result<std::sync::Arc<FontMetrics>> {
    if let Some(font) = fonts.get(name) {
        return Ok(font.clone());
    }
    let font = resources
        .and_then(|resources| dict_entry(doc, resources, b"Font"))
        .and_then(|fonts| fonts.get(name).ok())
        .and_then(|value| as_dict(doc, value))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "PDF font {} is missing or invalid in the active Resources dictionary",
                String::from_utf8_lossy(name)
            )
        })?;
    let metrics = std::sync::Arc::new(
        font_metrics(doc, font, budget)
            .map_err(|error| anyhow::anyhow!("font {}: {error}", String::from_utf8_lossy(name)))?,
    );
    fonts.insert(name.to_vec(), metrics.clone());
    Ok(metrics)
}

/// Resolve an inheritable page attribute through the page tree.
fn inherited<'a>(doc: &'a Document, page_id: lopdf::ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut current = page_id;
    for _ in 0..32 {
        let page = doc.get_dictionary(current).ok()?;
        if let Ok(value) = page.get(key) {
            let value = deref(doc, value)?;
            if !matches!(value, Object::Null) {
                return Some(value);
            }
        }
        let parent = page.get(b"Parent").ok().and_then(|value| match value {
            Object::Reference(id) => Some(*id),
            _ => None,
        })?;
        current = parent;
    }
    None
}

fn dict_entry<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a Dictionary> {
    as_dict(doc, dict.get(key).ok()?)
}

fn as_dict<'a>(doc: &'a Document, object: &'a Object) -> Option<&'a Dictionary> {
    match object {
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn deref<'a>(doc: &'a Document, object: &'a Object) -> Option<&'a Object> {
    match object {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

/// Resolve a reference while keeping its object id for CMap cycle checks.
fn deref_with_id<'a>(
    doc: &'a Document,
    object: &'a Object,
) -> Option<(Option<lopdf::ObjectId>, &'a Object)> {
    match object {
        Object::Reference(id) => doc.get_object(*id).ok().map(|value| (Some(*id), value)),
        other => Some((None, other)),
    }
}

/// Validate `/ToUnicode` mappings reachable from each page's Resources.
///
/// Docling's text-layer reader treats an unreadable CMap as absent and falls
/// back to the font encoding; RayRAG's native parser reports the damaged
/// mapping instead of guessing. Only structural CMap damage is checked here —
/// unusual but decodable font encodings stay Docling's business.
pub(crate) fn validate_font_mappings(doc: &Document) -> crate::Result<()> {
    let limit = super::pdf_stream::stream_limit_bytes();
    let cmap_dirs = super::pdf_render::ghostscript_cmap_dirs();
    let mut output_bytes = limit;
    let mut budget = PdfTextBudget {
        limit,
        font_mapping_bytes: limit,
        run_bytes: limit,
        output_bytes: &mut output_bytes,
        cmap_dirs: &cmap_dirs,
    };
    let mut pages: Vec<(u32, lopdf::ObjectId)> = doc
        .get_pages()
        .iter()
        .map(|(number, id)| (*number, *id))
        .collect();
    pages.sort_by_key(|(number, _)| *number);
    for (number, page_id) in pages {
        let resources = inherited(doc, page_id, b"Resources").and_then(|value| as_dict(doc, value));
        let mut visited = std::collections::HashSet::new();
        validate_resources_fonts(doc, resources, &mut budget, &mut visited, 0)
            .map_err(|error| anyhow::anyhow!("PDF page {number}: {error}"))?;
    }
    Ok(())
}

fn validate_resources_fonts(
    doc: &Document,
    resources: Option<&Dictionary>,
    budget: &mut PdfTextBudget<'_>,
    visited: &mut std::collections::HashSet<lopdf::ObjectId>,
    depth: usize,
) -> crate::Result<()> {
    if depth > 32 {
        return Ok(());
    }
    let Some(resources) = resources else {
        return Ok(());
    };
    if let Some(fonts) = dict_entry(doc, resources, b"Font") {
        for (name, value) in fonts.iter() {
            let Some(font) = as_dict(doc, value) else {
                continue;
            };
            validate_font_to_unicode(doc, font, budget).map_err(|error| {
                anyhow::anyhow!("font {}: {error}", String::from_utf8_lossy(name))
            })?;
        }
    }
    if let Some(xobjects) = dict_entry(doc, resources, b"XObject") {
        for (_name, value) in xobjects.iter() {
            let Some((object_id, object)) = deref_with_id(doc, value) else {
                continue;
            };
            if let Some(id) = object_id && !visited.insert(id) {
                continue;
            }
            let Ok(stream) = object.as_stream() else {
                continue;
            };
            let is_form = stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .map(|name| name == b"Form")
                .unwrap_or(false);
            if !is_form {
                continue;
            }
            let nested = dict_entry(doc, &stream.dict, b"Resources");
            validate_resources_fonts(doc, nested, budget, visited, depth + 1)?;
        }
    }
    Ok(())
}

fn validate_font_to_unicode(
    doc: &Document,
    font: &Dictionary,
    budget: &mut PdfTextBudget<'_>,
) -> crate::Result<()> {
    let Ok(object) = font.get(b"ToUnicode") else {
        return Ok(());
    };
    let (object_id, object) = deref_with_id(doc, object)
        .ok_or_else(|| anyhow::anyhow!("PDF /ToUnicode CMap reference cannot be resolved"))?;
    if matches!(object, Object::Null) {
        return Ok(());
    }
    let stream = object
        .as_stream()
        .map_err(|error| anyhow::anyhow!("PDF /ToUnicode CMap is not a stream: {error}"))?;
    let mut loader = CMapLoader::new(doc, CMapKind::Unicode, budget.limit, budget.cmap_dirs);
    loader.parse_stream(stream, object_id, "PDF /ToUnicode", &mut budget.font_mapping_bytes)?;
    Ok(())
}

fn font_metrics(
    doc: &Document,
    font: &Dictionary,
    budget: &mut PdfTextBudget<'_>,
) -> crate::Result<FontMetrics> {
    let cmap_dirs = budget.cmap_dirs;
    let subtype = font
        .get(b"Subtype")
        .and_then(Object::as_name)
        .unwrap_or_default();
    let two_byte = subtype == b"Type0";
    let mut metrics = FontMetrics {
        widths: HashMap::new(),
        default_width: 500.0,
        two_byte,
        to_unicode: HashMap::new(),
        codespaces: Vec::new(),
        encoding_cids: HashMap::new(),
        explicit_simple_encoding: false,
        fallback_encoding: HashMap::new(),
        fallback_encoding_error: None,
        unicode_encoding: None,
        cid_unicode: HashMap::new(),
        identity_cids: false,
        ascent: 0.75,
        descent: -0.25,
    };
    let mut to_unicode_codespaces = Vec::new();
    if let Ok(object) = font.get(b"ToUnicode") {
        let (object_id, object) = deref_with_id(doc, object)
            .ok_or_else(|| anyhow::anyhow!("PDF /ToUnicode CMap reference cannot be resolved"))?;
        if !matches!(object, Object::Null) {
            let stream = object
                .as_stream()
                .map_err(|error| anyhow::anyhow!("PDF /ToUnicode CMap is not a stream: {error}"))?;
            let mut loader = CMapLoader::new(
                doc,
                CMapKind::Unicode,
                budget.limit,
                cmap_dirs,
            );
            let cmap = loader.parse_stream(
                stream,
                object_id,
                "PDF /ToUnicode",
                &mut budget.font_mapping_bytes,
            )?;
            metrics.to_unicode = cmap.unicode;
            to_unicode_codespaces = cmap.codespaces;
        }
    }

    let mut encoding_codespaces = Vec::new();
    let mut encoding_cids = HashMap::new();
    let mut encoding_name: Option<Vec<u8>> = None;
    let mut encoding_registry: Option<Vec<u8>> = None;
    let mut encoding_ordering: Option<Vec<u8>> = None;
    let mut identity_cids = true;
    if two_byte {
        if let Ok(object) = font.get(b"Encoding") {
            let (object_id, object) = deref_with_id(doc, object)
                .ok_or_else(|| anyhow::anyhow!("PDF font Encoding reference cannot be resolved"))?;
            match object {
                Object::Null => {}
                Object::Name(name) => {
                    identity_cids = builtin_cmap_name(name);
                    encoding_name = Some(name.to_vec());
                    let cmap = resolve_named_cmap(
                        name,
                        CMapKind::Encoding,
                        cmap_dirs,
                        &mut budget.font_mapping_bytes,
                    );
                    encoding_registry = cmap.registry.clone();
                    encoding_ordering = cmap.ordering.clone();
                    encoding_codespaces = cmap.codespaces;
                    encoding_cids = cmap.cids;
                }
                Object::Stream(stream) => {
                    identity_cids = false;
                    let mut loader = CMapLoader::new(
                        doc,
                        CMapKind::Encoding,
                        budget.limit,
                        cmap_dirs,
                    );
                    let cmap = loader.parse_stream(
                        stream,
                        object_id,
                        "PDF font Encoding CMap",
                        &mut budget.font_mapping_bytes,
                    )?;
                    encoding_registry = cmap.registry.clone();
                    encoding_ordering = cmap.ordering.clone();
                    encoding_codespaces = cmap.codespaces;
                    encoding_cids = cmap.cids;
                }
                _ => anyhow::bail!("PDF Type0 font Encoding must be a CMap name or stream"),
            }
        }
        metrics.codespaces = if encoding_codespaces.is_empty() {
            to_unicode_codespaces
        } else {
            encoding_codespaces
        };
        metrics.encoding_cids = encoding_cids;
        metrics.identity_cids = identity_cids;
    }

    if !two_byte {
        if metrics.to_unicode.is_empty() {
            metrics.explicit_simple_encoding =
                parse_simple_font_encoding(doc, font, &mut metrics.to_unicode, budget)?;
        } else {
            let mut fallback = HashMap::new();
            match parse_simple_font_encoding(doc, font, &mut fallback, budget) {
                Ok(explicit) => {
                    metrics.explicit_simple_encoding = explicit;
                    metrics.fallback_encoding = fallback;
                }
                Err(error) if error.downcast_ref::<FontMappingLimitExceeded>().is_some() => {
                    return Err(error);
                }
                Err(error) => {
                    let message = error.to_string();
                    budget.font_mapping_bytes = budget
                        .font_mapping_bytes
                        .checked_sub(message.capacity() as u64)
                        .ok_or(FontMappingLimitExceeded)?;
                    metrics.fallback_encoding_error = Some(message);
                }
            }
        }
    }
    if two_byte {
        let descendants = optional_font_value(doc, font, b"DescendantFonts")?
            .ok_or_else(|| anyhow::anyhow!("PDF Type0 font has no DescendantFonts"))?
            .as_array()
            .map_err(|_| anyhow::anyhow!("PDF DescendantFonts must be an array"))?;
        anyhow::ensure!(
            descendants.len() == 1,
            "PDF DescendantFonts must contain one CID font"
        );
        let descendant = as_dict(doc, &descendants[0])
            .ok_or_else(|| anyhow::anyhow!("PDF DescendantFonts entry is not a font dictionary"))?;
        metrics.default_width = match optional_font_value(doc, descendant, b"DW")? {
            Some(value) => font_number(doc, value, "/DW")?,
            None => 1000.0,
        };
        if let Some(value) = optional_font_value(doc, descendant, b"W")? {
            let widths = value
                .as_array()
                .map_err(|_| anyhow::anyhow!("PDF /W must be an array"))?;
            parse_cid_widths(doc, widths, &mut metrics.widths, budget)?;
        }
        if let Some(value) = optional_font_value(doc, descendant, b"FontDescriptor")? {
            let descriptor = as_dict(doc, value)
                .ok_or_else(|| anyhow::anyhow!("PDF FontDescriptor must be a dictionary"))?;
            apply_descriptor(doc, descriptor, &mut metrics)?;
        }
        if metrics.to_unicode.is_empty() {
            apply_adobe_cid_unicode_fallback(
                doc,
                descendant,
                encoding_name.as_deref(),
                encoding_registry.as_deref(),
                encoding_ordering.as_deref(),
                cmap_dirs,
                budget,
                &mut metrics,
            );
        }
    } else {
        if let Some(value) = optional_font_value(doc, font, b"Widths")? {
            let widths = value
                .as_array()
                .map_err(|_| anyhow::anyhow!("PDF /Widths must be an array"))?;
            let first = match optional_font_value(doc, font, b"FirstChar")? {
                Some(value) => font_code(doc, value, 255, "/FirstChar")?,
                None => 0,
            };
            anyhow::ensure!(
                widths.len() <= 256 - usize::from(first),
                "PDF /Widths exceeds the single-byte character range"
            );
            for (offset, value) in widths.iter().enumerate() {
                let width = font_number(doc, value, "/Widths value")?;
                insert_font_width(&mut metrics.widths, first + offset as u16, width, budget)?;
            }
        }
        if let Some(value) = optional_font_value(doc, font, b"FontDescriptor")? {
            let descriptor = as_dict(doc, value)
                .ok_or_else(|| anyhow::anyhow!("PDF FontDescriptor must be a dictionary"))?;
            apply_descriptor(doc, descriptor, &mut metrics)?;
        }
    }
    let font_cost = (std::mem::size_of::<FontMetrics>() as u64).saturating_add(256);
    budget.font_mapping_bytes = budget
        .font_mapping_bytes
        .checked_sub(font_cost)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "PDF selected font tables exceed the RAYRAG_PDF_STREAM_LIMIT_BYTES page budget"
            )
        })?;
    Ok(metrics)
}

/// Extract the PDF string/name bytes of an object for `/CIDSystemInfo`.
fn pdf_object_bytes(doc: &Document, object: &Object) -> Option<Vec<u8>> {
    match deref(doc, object)? {
        Object::String(bytes, _) => Some(bytes.clone()),
        Object::Name(name) => Some(name.clone()),
        _ => None,
    }
}

/// `/CIDSystemInfo` Registry/Ordering strings, when present and well formed.
fn cid_system_info(doc: &Document, font: &Dictionary) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let Some(info) = optional_font_value(doc, font, b"CIDSystemInfo")
        .ok()
        .flatten()
        .and_then(|value| as_dict(doc, value))
    else {
        return (None, None);
    };
    let field = |key: &[u8]| -> Option<Vec<u8>> {
        let value = optional_font_value(doc, info, key).ok().flatten()?;
        pdf_object_bytes(doc, value)
    };
    (field(b"Registry"), field(b"Ordering"))
}

/// True for predefined Unicode CMap names (`UniGB-UCS2-H`, `UniJIS-UTF16-H`,
/// `UniCNS-UTF8-H`, `UniKS-UTF32-H`, ...). Their codes already carry Unicode.
fn unicode_predefined_cmap(name: &[u8]) -> bool {
    name.starts_with(b"Uni")
        && (name.windows(6).any(|window| window == b"-UCS2-")
            || name.windows(7).any(|window| window == b"-UTF16-")
            || name.windows(7).any(|window| window == b"-UTF32-")
            || name.windows(6).any(|window| window == b"-UTF8-"))
}

/// Unicode shape of a predefined `Uni*-UTF*` CMap name. UCS2 names keep the
/// historical UTF-16 code-unit decoding path and return `None`.
fn unicode_cmap_name_kind(name: &[u8]) -> Option<UnicodeCmapKind> {
    if name.windows(7).any(|window| window == b"-UTF16-") {
        Some(UnicodeCmapKind::Utf16)
    } else if name.windows(7).any(|window| window == b"-UTF32-") {
        Some(UnicodeCmapKind::Utf32)
    } else if name.windows(6).any(|window| window == b"-UTF8-") {
        Some(UnicodeCmapKind::Utf8)
    } else {
        None
    }
}

/// Map an Adobe `/CIDSystemInfo` Registry/Ordering pair to the collection name
/// used by `Adobe-<collection>-UCS2` resources.
fn adobe_collection_name(registry: Option<&[u8]>, ordering: &[u8]) -> Option<&'static str> {
    if let Some(registry) = registry
        && registry != b"Adobe"
    {
        return None;
    }
    match ordering {
        b"GB1" => Some("GB1"),
        b"Japan1" => Some("Japan1"),
        b"CNS1" => Some("CNS1"),
        b"Korea1" => Some("Korea1"),
        _ => None,
    }
}

/// Collection hint from a predefined CMap name (`GBK-EUC-H`, `90ms-RKSJ-H`,
/// `B5pc-H`, `KSC-EUC-H`, ...). Used only when no `/CIDSystemInfo` exists.
fn encoding_name_collection(name: &[u8]) -> Option<&'static str> {
    const GB1: &[&[u8]] = &[b"UniGB", b"GB-", b"GBK", b"GBpc", b"GBT"];
    const JAPAN1: &[&[u8]] = &[
        b"UniJIS",
        b"90ms-RKSJ",
        b"90msp-RKSJ",
        b"90pv-RKSJ",
        b"83pv-RKSJ",
        b"78-RKSJ",
        b"78-EUC",
        b"78ms-RKSJ",
        b"78-H",
        b"78-V",
        b"Add-RKSJ",
        b"Ext-RKSJ",
        b"EUC-H",
        b"EUC-V",
        b"Ext-H",
        b"Ext-V",
    ];
    const CNS1: &[&[u8]] = &[b"UniCNS", b"B5", b"ETen", b"CNS", b"HK", b"ETHK"];
    const KOREA1: &[&[u8]] = &[b"UniKS", b"KSC", b"UHC"];
    if GB1.iter().any(|prefix| name.starts_with(prefix)) {
        return Some("GB1");
    }
    if JAPAN1.iter().any(|prefix| name.starts_with(prefix)) {
        return Some("Japan1");
    }
    if CNS1.iter().any(|prefix| name.starts_with(prefix)) {
        return Some("CNS1");
    }
    if KOREA1.iter().any(|prefix| name.starts_with(prefix)) {
        return Some("Korea1");
    }
    None
}

/// Load `Adobe-<collection>-UCS2` from the Ghostscript/Adobe CMap resource
/// directories and invert it into a CID-to-Unicode table. Missing, malformed or
/// over-budget resources leave the budget untouched and return an empty table.
fn load_adobe_cid_unicode(
    collection: &str,
    cmap_dirs: &[PathBuf],
    remaining: &mut u64,
) -> HashMap<u16, String> {
    let mut map = HashMap::new();
    if cmap_dirs.is_empty() {
        return map;
    }
    let name = format!("Adobe-{collection}-UCS2");
    let mut budget = *remaining;
    let cmap = resolve_named_cmap(name.as_bytes(), CMapKind::Unicode, cmap_dirs, &mut budget);
    *remaining = budget;
    for (code, text) in cmap.unicode {
        if code.width == 2
            && let Ok(cid) = u16::try_from(code.value)
        {
            map.insert(cid, text);
        }
    }
    map
}

/// Fill the CID-to-Unicode / predefined Unicode fallback for a Type0 font that
/// ships no `/ToUnicode`. Width lookup stays keyed by CID through the existing
/// `/Encoding` CMap; only text decoding gains a fallback here.
fn apply_adobe_cid_unicode_fallback(
    doc: &Document,
    descendant: &Dictionary,
    encoding_name: Option<&[u8]>,
    encoding_registry: Option<&[u8]>,
    encoding_ordering: Option<&[u8]>,
    cmap_dirs: &[PathBuf],
    budget: &mut PdfTextBudget<'_>,
    metrics: &mut FontMetrics,
) {
    if !metrics.two_byte || !metrics.to_unicode.is_empty() || !metrics.cid_unicode.is_empty() {
        return;
    }
    if let Some(name) = encoding_name
        && unicode_predefined_cmap(name)
    {
        metrics.unicode_encoding = unicode_cmap_name_kind(name);
        return;
    }
    let (descendant_registry, descendant_ordering) = cid_system_info(doc, descendant);
    let collection = descendant_ordering
        .as_deref()
        .and_then(|ordering| adobe_collection_name(descendant_registry.as_deref(), ordering))
        .or_else(|| {
            encoding_ordering
                .and_then(|ordering| adobe_collection_name(encoding_registry, ordering))
        })
        .or_else(|| encoding_name.and_then(encoding_name_collection));
    let Some(collection) = collection else {
        return;
    };
    if metrics.encoding_cids.is_empty() && !metrics.identity_cids {
        return;
    }
    metrics.cid_unicode =
        load_adobe_cid_unicode(collection, cmap_dirs, &mut budget.font_mapping_bytes);
}

fn base_font_encoding(name: &[u8]) -> crate::Result<[Option<u16>; 256]> {
    anyhow::ensure!(
        matches!(
            name,
            b"StandardEncoding" | b"WinAnsiEncoding" | b"MacRomanEncoding" | b"MacExpertEncoding"
        ),
        "PDF font Encoding {} is unsupported without a usable ToUnicode map",
        String::from_utf8_lossy(name)
    );
    let mut font = Dictionary::new();
    font.set("Type", "Font");
    font.set("Encoding", Object::Name(name.to_vec()));
    let document = Document::new();
    let lopdf::Encoding::OneByteEncoding(table) = font.get_font_encoding(&document)? else {
        anyhow::bail!("PDF font Encoding did not resolve to a single-byte table");
    };
    Ok(std::array::from_fn(|index| {
        table[index].map(|glyph| glyph.utf16_code_unit())
    }))
}

fn adobe_glyph_character(name: &str) -> crate::Result<Option<char>> {
    let mut encoding = Dictionary::new();
    encoding.set(
        "Differences",
        vec![Object::Integer(0), Object::Name(name.as_bytes().to_vec())],
    );
    let mut font = Dictionary::new();
    font.set("Type", "Font");
    font.set("Encoding", encoding);
    let document = Document::new();
    match font.get_font_encoding(&document)? {
        lopdf::Encoding::Differences(differences) => Ok(differences
            .map
            .get(&0)
            .and_then(|glyph| char::from_u32(u32::from(glyph.utf16_code_unit())))),
        _ => Ok(None),
    }
}

fn glyph_name_unicode(name: &[u8]) -> crate::Result<String> {
    if name == b".notdef" {
        return Ok(String::new());
    }
    let name = std::str::from_utf8(name)
        .map_err(|_| anyhow::anyhow!("PDF font Differences glyph name is not ASCII"))?;
    let name = name.split('.').next().unwrap_or_default();
    let mut text = String::new();
    for component in name.split('_') {
        anyhow::ensure!(
            !component.is_empty(),
            "PDF font Differences contains an empty glyph component"
        );
        if let Some(hex) = component
            .strip_prefix("uni")
            .filter(|hex| !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            anyhow::ensure!(
                hex.len().is_multiple_of(4),
                "PDF font Differences glyph {component} has invalid Unicode groups"
            );
            let units = hex.as_bytes().chunks_exact(4).map(|group| {
                u16::from_str_radix(std::str::from_utf8(group).expect("hexadecimal ASCII"), 16)
                    .expect("four hexadecimal digits")
            });
            for character in char::decode_utf16(units) {
                text.push(character.map_err(|_| {
                    anyhow::anyhow!("PDF font Differences glyph {component} has invalid Unicode")
                })?);
            }
        } else if let Some(hex) = component.strip_prefix('u').filter(|hex| {
            (4..=6).contains(&hex.len()) && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            let value = u32::from_str_radix(hex, 16)
                .ok()
                .and_then(char::from_u32)
                .ok_or_else(|| {
                    anyhow::anyhow!("PDF font Differences glyph {component} has invalid Unicode")
                })?;
            text.push(value);
        } else if let Some(character) = adobe_glyph_character(component)? {
            text.push(character);
        } else {
            anyhow::bail!(
                "PDF font Differences glyph {component} is unsupported; export the PDF with a ToUnicode map"
            );
        }
    }
    Ok(text)
}

fn parse_simple_font_encoding(
    doc: &Document,
    font: &Dictionary,
    map: &mut HashMap<CMapCode, String>,
    budget: &mut PdfTextBudget<'_>,
) -> crate::Result<bool> {
    let Some(value) = optional_font_value(doc, font, b"Encoding")? else {
        return Ok(false);
    };
    let (base, differences) = match value {
        Object::Name(name) => (base_font_encoding(name)?, None),
        Object::Dictionary(encoding) => {
            if let Some(value) = optional_font_value(doc, encoding, b"Type")? {
                anyhow::ensure!(
                    value.as_name().ok() == Some(b"Encoding"),
                    "PDF font Encoding dictionary has an invalid Type"
                );
            }
            let name = optional_font_value(doc, encoding, b"BaseEncoding")?
                .map(|value| {
                    value
                        .as_name()
                        .map_err(|_| anyhow::anyhow!("PDF font BaseEncoding must be a name"))
                })
                .transpose()?
                .unwrap_or(b"StandardEncoding");
            (
                base_font_encoding(name)?,
                optional_font_value(doc, encoding, b"Differences")?,
            )
        }
        _ => anyhow::bail!("PDF font Encoding must be a name or dictionary"),
    };
    for (code, glyph) in base.iter().enumerate() {
        if let Some(glyph) = glyph {
            let character = char::from_u32(u32::from(*glyph)).ok_or_else(|| {
                anyhow::anyhow!("PDF font base Encoding contains invalid Unicode")
            })?;
            insert_cmap_mapping(
                map,
                CMapCode::single(code as u16),
                character.to_string(),
                &mut budget.font_mapping_bytes,
            )?;
        }
    }
    if let Some(value) = differences {
        let values = value
            .as_array()
            .map_err(|_| anyhow::anyhow!("PDF font Differences must be an array"))?;
        let mut code = None;
        for value in values {
            let value = deref(doc, value).ok_or_else(|| {
                anyhow::anyhow!("PDF font Differences reference cannot be resolved")
            })?;
            match value {
                Object::Integer(value) => {
                    anyhow::ensure!(
                        (0..=255).contains(value),
                        "PDF font Differences code must be from 0 through 255"
                    );
                    code = Some(*value as u16);
                }
                Object::Name(name) => {
                    let current = code.filter(|code| *code <= 255).ok_or_else(|| {
                        anyhow::anyhow!("PDF font Differences glyph has no valid character code")
                    })?;
                    insert_cmap_mapping(
                        map,
                        CMapCode::single(current),
                        glyph_name_unicode(name)?,
                        &mut budget.font_mapping_bytes,
                    )?;
                    code = Some(current + 1);
                }
                _ => anyhow::bail!(
                    "PDF font Differences entries must be integer codes or glyph names"
                ),
            }
        }
    }
    Ok(true)
}

fn optional_font_value<'a>(
    doc: &'a Document,
    font: &'a Dictionary,
    key: &[u8],
) -> crate::Result<Option<&'a Object>> {
    let Ok(value) = font.get(key) else {
        return Ok(None);
    };
    let value = deref(doc, value).ok_or_else(|| {
        anyhow::anyhow!(
            "PDF font /{} reference cannot be resolved",
            String::from_utf8_lossy(key)
        )
    })?;
    Ok(if matches!(value, Object::Null) {
        None
    } else {
        Some(value)
    })
}

fn font_number(doc: &Document, object: &Object, field: &str) -> crate::Result<f64> {
    deref(doc, object)
        .and_then(as_number)
        .filter(|value| value.is_finite())
        .ok_or_else(|| anyhow::anyhow!("PDF font {field} must be a finite number"))
}

fn font_code(doc: &Document, object: &Object, maximum: u16, field: &str) -> crate::Result<u16> {
    let number = font_number(doc, object, field)?;
    anyhow::ensure!(
        number.fract() == 0.0 && number >= 0.0 && number <= f64::from(maximum),
        "PDF font {field} must be an integer from 0 through {maximum}"
    );
    Ok(number as u16)
}

fn insert_font_width(
    out: &mut HashMap<u16, f64>,
    code: u16,
    width: f64,
    budget: &mut PdfTextBudget<'_>,
) -> crate::Result<()> {
    budget.font_mapping_bytes = budget.font_mapping_bytes.checked_sub(64).ok_or_else(|| {
        anyhow::anyhow!("PDF width expansion exceeds the RAYRAG_PDF_STREAM_LIMIT_BYTES page budget")
    })?;
    out.insert(code, width);
    Ok(())
}

fn apply_descriptor(
    doc: &Document,
    descriptor: &Dictionary,
    metrics: &mut FontMetrics,
) -> crate::Result<()> {
    if !metrics.two_byte {
        if let Some(value) = optional_font_value(doc, descriptor, b"MissingWidth")? {
            metrics.default_width = font_number(doc, value, "/MissingWidth")?;
        }
    }
    if let Some(value) = optional_font_value(doc, descriptor, b"Ascent")? {
        metrics.ascent = (font_number(doc, value, "/Ascent")? / 1000.0).clamp(0.5, 1.2);
    }
    if let Some(value) = optional_font_value(doc, descriptor, b"Descent")? {
        metrics.descent = (font_number(doc, value, "/Descent")? / 1000.0).clamp(-0.6, 0.0);
    }
    Ok(())
}

/// Width assignments, including repeated ranges, consume the page font budget.
fn parse_cid_widths(
    doc: &Document,
    widths: &[Object],
    out: &mut HashMap<u16, f64>,
    budget: &mut PdfTextBudget<'_>,
) -> crate::Result<()> {
    let mut index = 0;
    while index < widths.len() {
        let start = font_code(doc, &widths[index], u16::MAX, "/W start CID")?;
        let next = widths
            .get(index + 1)
            .and_then(|value| deref(doc, value))
            .ok_or_else(|| anyhow::anyhow!("PDF /W has an incomplete width entry"))?;
        match next {
            Object::Array(list) => {
                anyhow::ensure!(
                    list.len() <= 65536 - usize::from(start),
                    "PDF /W array exceeds the CID range"
                );
                for (offset, value) in list.iter().enumerate() {
                    let width = font_number(doc, value, "/W width")?;
                    insert_font_width(out, start + offset as u16, width, budget)?;
                }
                index += 2;
            }
            end => {
                let end = font_code(doc, end, u16::MAX, "/W end CID")?;
                anyhow::ensure!(end >= start, "PDF /W has a descending CID range");
                let value = widths
                    .get(index + 2)
                    .ok_or_else(|| anyhow::anyhow!("PDF /W range has no width"))?;
                let width = font_number(doc, value, "/W width")?;
                for code in start..=end {
                    insert_font_width(out, code, width, budget)?;
                }
                index += 3;
            }
        }
    }
    Ok(())
}

/// Borrowed tokens keep CMap parsing independent of line breaks and token counts.
#[derive(Debug, PartialEq)]
enum CMapToken<'a> {
    Hex(&'a [u8]),
    Literal(&'a [u8]),
    Word(&'a [u8]),
    ArrayStart,
    ArrayEnd,
}

const CMAP_CODE_MAX_BYTES: usize = 4;
const CMAP_USE_DEPTH_LIMIT: usize = 32;

fn cmap_whitespace(byte: u8) -> bool {
    byte == 0 || byte.is_ascii_whitespace()
}

/// A CMap character code. The byte width is part of the key so that `<00>`
/// and `<0000>` never alias each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct CMapCode {
    width: u8,
    value: u32,
}

impl CMapCode {
    fn single(value: u16) -> Self {
        debug_assert!(value <= u16::from(u8::MAX));
        Self {
            width: 1,
            value: u32::from(value),
        }
    }

    
}

/// One rectangular codespace range: every byte position is bounded
/// independently, as required by Adobe TN #5014 (not a numeric interval).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CodeSpaceRange {
    width: u8,
    start: [u8; CMAP_CODE_MAX_BYTES],
    end: [u8; CMAP_CODE_MAX_BYTES],
}

impl CodeSpaceRange {
    fn new(start: &[u8], end: &[u8], what: &str) -> crate::Result<Self> {
        anyhow::ensure!(
            (1..=CMAP_CODE_MAX_BYTES).contains(&start.len()),
            "{what} codespace range must contain one through four bytes"
        );
        anyhow::ensure!(
            start.len() == end.len(),
            "{what} codespace range lengths do not match"
        );
        anyhow::ensure!(
            start.iter().zip(end).all(|(low, high)| low <= high),
            "{what} codespace range is invalid"
        );
        let mut low = [0u8; CMAP_CODE_MAX_BYTES];
        low[..start.len()].copy_from_slice(start);
        let mut high = [0u8; CMAP_CODE_MAX_BYTES];
        high[..end.len()].copy_from_slice(end);
        Ok(Self {
            width: start.len() as u8,
            start: low,
            end: high,
        })
    }

    fn constant(start: &[u8], end: &[u8]) -> Self {
        Self::new(start, end, "predefined CMap").expect("static CMap codespace range")
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        let width = usize::from(self.width);
        bytes.len() >= width
            && (0..width)
                .all(|index| self.start[index] <= bytes[index] && bytes[index] <= self.end[index])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CMapKind {
    Unicode,
    Encoding,
}

/// Unicode decoding shape implied by a predefined `Uni*-UTF*` CMap name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnicodeCmapKind {
    Utf16,
    Utf8,
    Utf32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CMapSection {
    Codespace,
    BfChar,
    BfRange,
    CidChar,
    CidRange,
}

#[derive(Debug, Default)]
struct ParsedCMap {
    codespaces: Vec<CodeSpaceRange>,
    unicode: HashMap<CMapCode, String>,
    cids: HashMap<CMapCode, u16>,
    /// `/Name usecmap` operands, resolved by [`CMapLoader`].
    base_names: Vec<Vec<u8>>,
    /// `/CIDSystemInfo` Registry/Ordering strings from a resource or embedded
    /// CMap, used to pick an Adobe CID-to-Unicode collection for fonts without
    /// `/ToUnicode`.
    registry: Option<Vec<u8>>,
    ordering: Option<Vec<u8>>,
}

struct CMapReader<'a, 'w> {
    bytes: &'a [u8],
    what: &'w str,
    offset: usize,
}

impl<'a, 'w> CMapReader<'a, 'w> {
    fn new(bytes: &'a [u8], what: &'w str) -> Self {
        Self {
            bytes,
            what,
            offset: 0,
        }
    }

    fn next(&mut self) -> crate::Result<Option<CMapToken<'a>>> {
        while self.offset < self.bytes.len() {
            let start = self.offset;
            let byte = self.bytes[self.offset];
            self.offset += 1;
            match byte {
                byte if cmap_whitespace(byte) => continue,
                b'%' => {
                    while self.offset < self.bytes.len()
                        && !matches!(self.bytes[self.offset], b'\n' | b'\r')
                    {
                        self.offset += 1;
                    }
                }
                b'(' => {
                    let mut depth = 1;
                    while self.offset < self.bytes.len() && depth > 0 {
                        match self.bytes[self.offset] {
                            b'\\' => self.offset += 1,
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        self.offset += 1;
                    }
                    anyhow::ensure!(
                        depth == 0,
                        "{} has an unterminated literal string",
                        self.what
                    );
                    return Ok(Some(CMapToken::Literal(
                        &self.bytes[start + 1..self.offset - 1],
                    )));
                }
                b'<' if self.bytes.get(self.offset) == Some(&b'<') => {
                    self.offset += 1;
                    return Ok(Some(CMapToken::Word(&self.bytes[start..self.offset])));
                }
                b'<' => {
                    let end = self.bytes[self.offset..]
                        .iter()
                        .position(|byte| *byte == b'>')
                        .map(|length| self.offset + length)
                        .ok_or_else(|| {
                            anyhow::anyhow!("{} has an unterminated hex string", self.what)
                        })?;
                    let value = &self.bytes[self.offset..end];
                    self.offset = end + 1;
                    return Ok(Some(CMapToken::Hex(value)));
                }
                b'[' => return Ok(Some(CMapToken::ArrayStart)),
                b']' => return Ok(Some(CMapToken::ArrayEnd)),
                b'/' => {
                    while self.offset < self.bytes.len()
                        && !cmap_whitespace(self.bytes[self.offset])
                        && !b"<>[]()%/".contains(&self.bytes[self.offset])
                    {
                        self.offset += 1;
                    }
                    return Ok(Some(CMapToken::Word(&self.bytes[start..self.offset])));
                }
                b'>' => {
                    if self.bytes.get(self.offset) == Some(&b'>') {
                        self.offset += 1;
                    }
                    return Ok(Some(CMapToken::Word(&self.bytes[start..self.offset])));
                }
                b')' => anyhow::bail!("{} has an unmatched literal string delimiter", self.what),
                _ => {
                    while self.offset < self.bytes.len()
                        && !cmap_whitespace(self.bytes[self.offset])
                        && !b"<>[]()%/".contains(&self.bytes[self.offset])
                    {
                        self.offset += 1;
                    }
                    return Ok(Some(CMapToken::Word(&self.bytes[start..self.offset])));
                }
            }
        }
        Ok(None)
    }

    fn string_bytes(&mut self) -> crate::Result<Vec<u8>> {
        match self.next()? {
            Some(token) => cmap_string_bytes(token, self.what),
            None => anyhow::bail!("{} mapping requires a byte string", self.what),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("PDF font mapping expansion exceeds the RAYRAG_PDF_STREAM_LIMIT_BYTES page budget")]
struct FontMappingLimitExceeded;

/// Bound expanded mapping text and per-entry work, including overwritten entries.
fn insert_cmap_mapping(
    map: &mut HashMap<CMapCode, String>,
    code: CMapCode,
    text: String,
    remaining: &mut u64,
) -> crate::Result<()> {
    let cost = (text.capacity() as u64).saturating_add(64);
    *remaining = remaining
        .checked_sub(cost)
        .ok_or(FontMappingLimitExceeded)?;
    map.insert(code, text);
    Ok(())
}

fn insert_cid_mapping(
    map: &mut HashMap<CMapCode, u16>,
    code: CMapCode,
    cid: u16,
    remaining: &mut u64,
) -> crate::Result<()> {
    *remaining = remaining.checked_sub(64).ok_or(FontMappingLimitExceeded)?;
    map.insert(code, cid);
    Ok(())
}

/// Every mapping entry costs at least 64 bytes, so fail before expanding a
/// huge (up to 32-bit code) range one entry at a time.
fn check_cmap_range_budget(count: u64, remaining: u64) -> crate::Result<()> {
    if count.saturating_mul(64) > remaining {
        return Err(FontMappingLimitExceeded.into());
    }
    Ok(())
}

fn cmap_cid(word: &[u8], what: &str) -> crate::Result<u16> {
    let text = std::str::from_utf8(word)
        .map_err(|_| anyhow::anyhow!("{what} CID is not an integer"))?;
    let value: u32 = text
        .parse()
        .map_err(|_| anyhow::anyhow!("{what} CID is not an integer"))?;
    u16::try_from(value).map_err(|_| anyhow::anyhow!("{what} CID must be from 0 through 65535"))
}

fn cmap_source_code(bytes: &[u8], what: &str) -> crate::Result<(u32, usize)> {
    anyhow::ensure!(
        (1..=CMAP_CODE_MAX_BYTES).contains(&bytes.len()),
        "{what} source codes must contain one through four bytes"
    );
    let value = bytes
        .iter()
        .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
    Ok((value, bytes.len()))
}

fn merge_cmap(target: &mut ParsedCMap, source: ParsedCMap) {
    target.codespaces.extend(source.codespaces);
    target.unicode.extend(source.unicode);
    target.cids.extend(source.cids);
    if target.registry.is_none() {
        target.registry = source.registry;
    }
    if target.ordering.is_none() {
        target.ordering = source.ordering;
    }
}

#[derive(Debug, Clone, Copy)]
enum PredefinedCMapShape {
    TwoByte,
    OneByte,
    Utf8,
    Utf32,
    ShiftJis,
    Euc,
    Gbk,
    Big5,
    Ksc,
}

/// Codespace geometry for mainstream predefined CMap names. Full Adobe
/// CID/Unicode tables are not embedded: identity and Uni*/RKSJ/EUC/GBK/Big5/
/// UHC encodings only need correct byte segmentation here, while explicit
/// mappings in the stream still override everything.
fn predefined_cmap_codespaces(name: &[u8], kind: CMapKind) -> Option<Vec<CodeSpaceRange>> {
    let shape = match name {
        b"Identity-H" | b"Identity-V" | b"Identity" | b"Adobe-Identity-UCS" => {
            PredefinedCMapShape::TwoByte
        }
        b"OneByteIdentityH" | b"OneByteIdentityV" => PredefinedCMapShape::OneByte,
        b"Adobe-Japan1-UCS2" | b"Adobe-GB1-UCS2" | b"Adobe-CNS1-UCS2" | b"Adobe-Korea1-UCS2"
            if kind == CMapKind::Unicode =>
        {
            PredefinedCMapShape::TwoByte
        }
        _ if kind != CMapKind::Encoding => return None,
        _ if name.starts_with(b"Uni") => {
            if name.windows(6).any(|window| window == b"-UCS2-")
                || name.windows(7).any(|window| window == b"-UTF16-")
            {
                PredefinedCMapShape::TwoByte
            } else if name.windows(7).any(|window| window == b"-UTF32-") {
                PredefinedCMapShape::Utf32
            } else if name.windows(6).any(|window| window == b"-UTF8-") {
                PredefinedCMapShape::Utf8
            } else {
                return None;
            }
        }
        _ if name.starts_with(b"B5")
            || name.starts_with(b"ETen")
            || name.starts_with(b"CNS")
            || name.starts_with(b"HK")
            || name.starts_with(b"ETHK") =>
        {
            PredefinedCMapShape::Big5
        }
        _ if name.starts_with(b"KSC") => PredefinedCMapShape::Ksc,
        _ if name.starts_with(b"GB") => PredefinedCMapShape::Gbk,
        _ if name.ends_with(b"-RKSJ-H")
            || name.ends_with(b"-RKSJ-V")
            || name == b"RKSJ-H"
            || name == b"RKSJ-V" =>
        {
            PredefinedCMapShape::ShiftJis
        }
        _ if name.ends_with(b"-EUC-H")
            || name.ends_with(b"-EUC-V")
            || name == b"EUC-H"
            || name == b"EUC-V" =>
        {
            PredefinedCMapShape::Euc
        }
        _ => return None,
    };
    let ranges = match shape {
        PredefinedCMapShape::TwoByte => vec![CodeSpaceRange::constant(&[0, 0], &[0xff, 0xff])],
        PredefinedCMapShape::OneByte => vec![CodeSpaceRange::constant(&[0], &[0xff])],
        PredefinedCMapShape::Utf32 => {
            vec![CodeSpaceRange::constant(&[0, 0, 0, 0], &[0xff; 4])]
        }
        PredefinedCMapShape::Utf8 => vec![
            CodeSpaceRange::constant(&[0x00], &[0x7f]),
            CodeSpaceRange::constant(&[0xc2, 0x80], &[0xdf, 0xbf]),
            CodeSpaceRange::constant(&[0xe0, 0x80, 0x80], &[0xef, 0xbf, 0xbf]),
            CodeSpaceRange::constant(
                &[0xf0, 0x80, 0x80, 0x80],
                &[0xf4, 0xbf, 0xbf, 0xbf],
            ),
        ],
        PredefinedCMapShape::ShiftJis => vec![
            CodeSpaceRange::constant(&[0x00], &[0x80]),
            CodeSpaceRange::constant(&[0xa0], &[0xdf]),
            CodeSpaceRange::constant(&[0x81, 0x40], &[0x9f, 0xfc]),
            CodeSpaceRange::constant(&[0xe0, 0x40], &[0xfc, 0xfc]),
        ],
        PredefinedCMapShape::Euc => vec![
            CodeSpaceRange::constant(&[0x00], &[0x7f]),
            CodeSpaceRange::constant(&[0xa1, 0xa1], &[0xfe, 0xfe]),
        ],
        PredefinedCMapShape::Gbk | PredefinedCMapShape::Big5 => vec![
            CodeSpaceRange::constant(&[0x00], &[0x7f]),
            CodeSpaceRange::constant(&[0x81, 0x40], &[0xfe, 0xfe]),
        ],
        PredefinedCMapShape::Ksc => vec![
            CodeSpaceRange::constant(&[0x00], &[0x7f]),
            CodeSpaceRange::constant(&[0x81, 0x41], &[0xfe, 0xfe]),
        ],
    };
    Some(ranges)
}

fn named_cmap(name: &[u8], kind: CMapKind) -> ParsedCMap {
    ParsedCMap {
        codespaces: predefined_cmap_codespaces(name, kind).unwrap_or_default(),
        ..ParsedCMap::default()
    }
}

/// Maximum size of one Ghostscript/Adobe CMap resource file.
const CMAP_RESOURCE_MAX_BYTES: u64 = 8 << 20;
/// Maximum length of a CMap resource name accepted from a PDF.
const CMAP_RESOURCE_MAX_NAME_BYTES: usize = 128;

/// Identity CMaps are simple code-to-CID passes and need no resource file;
/// parsing the 65,536-entry Identity-H file would only waste the page budget.
fn builtin_cmap_name(name: &[u8]) -> bool {
    matches!(
        name,
        b"Identity-H"
            | b"Identity-V"
            | b"Identity"
            | b"Adobe-Identity-UCS"
            | b"OneByteIdentityH"
            | b"OneByteIdentityV"
    )
}

/// Validate a PDF-supplied CMap name before using it as a file name inside the
/// resource directory: plain Adobe names only, no separators, dots or `..`.
fn cmap_resource_file_name(name: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(name).ok()?;
    if name.is_empty()
        || name.len() > CMAP_RESOURCE_MAX_NAME_BYTES
        || name.starts_with('.')
        || name.contains("..")
    {
        return None;
    }
    name.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        .then_some(name)
}

fn read_cmap_resource(dirs: &[PathBuf], file_name: &str) -> Option<Vec<u8>> {
    for dir in dirs {
        let path = dir.join(file_name);
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > CMAP_RESOURCE_MAX_BYTES {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(metadata.len() as usize + 1);
        if file
            .take(CMAP_RESOURCE_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > CMAP_RESOURCE_MAX_BYTES
        {
            continue;
        }
        return Some(bytes);
    }
    None
}

struct PredefinedCMapLoader<'a> {
    dirs: &'a [PathBuf],
    kind: CMapKind,
    active: Vec<Vec<u8>>,
}

impl PredefinedCMapLoader<'_> {
    /// Read one Adobe CMap file plus its `usecmap` chain. The budget is
    /// transactional: a missing, malformed, cyclic or oversized resource leaves
    /// `remaining` untouched so the caller can fall back cleanly.
    fn load(&mut self, name: &[u8], remaining: &mut u64, depth: usize) -> Option<ParsedCMap> {
        if depth >= CMAP_USE_DEPTH_LIMIT
            || self.active.iter().any(|active| active.as_slice() == name)
        {
            return None;
        }
        let file_name = cmap_resource_file_name(name)?;
        let bytes = read_cmap_resource(self.dirs, file_name)?;
        let mut budget = *remaining;
        let local = parse_cmap_program(&bytes, self.kind, "predefined CMap", &mut budget).ok()?;
        self.active.push(name.to_vec());
        let mut merged = ParsedCMap::default();
        for base in &local.base_names {
            if let Some(base_cmap) = self.load(base, &mut budget, depth + 1) {
                merge_cmap(&mut merged, base_cmap);
            } else {
                merge_cmap(&mut merged, named_cmap(base, self.kind));
            }
        }
        self.active.pop();
        merge_cmap(&mut merged, local);
        *remaining = budget;
        Some(merged)
    }
}

/// Resolve a CMap name from the Ghostscript/Adobe CMap resource directories,
/// falling back to the hard-coded codespace shapes when no readable resource is
/// available. Unknown external names stay tolerated like pdfminer.
fn resolve_named_cmap(
    name: &[u8],
    kind: CMapKind,
    dirs: &[PathBuf],
    remaining: &mut u64,
) -> ParsedCMap {
    if !builtin_cmap_name(name) && !dirs.is_empty() {
        let mut loader = PredefinedCMapLoader {
            dirs,
            kind,
            active: Vec::new(),
        };
        let mut budget = *remaining;
        if let Some(mut cmap) = loader.load(name, &mut budget, 0) {
            if cmap.codespaces.is_empty() {
                cmap.codespaces = predefined_cmap_codespaces(name, kind).unwrap_or_default();
            }
            *remaining = budget;
            return cmap;
        }
    }
    named_cmap(name, kind)
}

/// Resolves embedded `/UseCMap` streams and `usecmap` names while parsing a
/// CMap. Unknown external names are tolerated like pdfminer's CMapNotFound
/// suppression: local mappings still apply.
struct CMapLoader<'a> {
    doc: &'a Document,
    kind: CMapKind,
    limit: u64,
    cmap_dirs: &'a [PathBuf],
    active: Vec<lopdf::ObjectId>,
    depth: usize,
}

impl<'a> CMapLoader<'a> {
    fn new(doc: &'a Document, kind: CMapKind, limit: u64, cmap_dirs: &'a [PathBuf]) -> Self {
        Self {
            doc,
            kind,
            limit,
            cmap_dirs,
            active: Vec::new(),
            depth: 0,
        }
    }

    fn parse_stream(
        &mut self,
        stream: &lopdf::Stream,
        object_id: Option<lopdf::ObjectId>,
        what: &str,
        remaining: &mut u64,
    ) -> crate::Result<ParsedCMap> {
        if let Some(id) = object_id {
            anyhow::ensure!(
                !self.active.contains(&id),
                "{what} UseCMap has a cyclic reference"
            );
        }
        anyhow::ensure!(
            self.depth < CMAP_USE_DEPTH_LIMIT,
            "{what} UseCMap nesting exceeds {CMAP_USE_DEPTH_LIMIT} levels"
        );
        if let Some(id) = object_id {
            self.active.push(id);
        }
        self.depth += 1;
        let result = self.parse_stream_inner(stream, what, remaining);
        self.depth -= 1;
        if object_id.is_some() {
            self.active.pop();
        }
        result
    }

    fn parse_stream_inner(
        &mut self,
        stream: &lopdf::Stream,
        what: &str,
        remaining: &mut u64,
    ) -> crate::Result<ParsedCMap> {
        let content =
            super::pdf_stream::plain_content_limited_in(self.doc, stream, self.limit, what)?;
        let local = parse_cmap_program(&content, self.kind, what, remaining)?;
        drop(content);
        let mut merged = ParsedCMap::default();
        if let Ok(value) = stream.dict.get(b"UseCMap") {
            let (base_id, base_object) = deref_with_id(self.doc, value).ok_or_else(|| {
                anyhow::anyhow!("{what} UseCMap reference cannot be resolved")
            })?;
            if !matches!(base_object, Object::Null) {
                match base_object {
                    Object::Name(name) => merge_cmap(
                        &mut merged,
                        resolve_named_cmap(name, self.kind, self.cmap_dirs, remaining),
                    ),
                    Object::Stream(base_stream) => {
                        let base = self.parse_stream(base_stream, base_id, what, remaining)?;
                        merge_cmap(&mut merged, base);
                    }
                    _ => anyhow::bail!("{what} UseCMap must be a CMap name or stream"),
                }
            }
        }
        for name in &local.base_names {
            merge_cmap(
                &mut merged,
                resolve_named_cmap(name, self.kind, self.cmap_dirs, remaining),
            );
        }
        merge_cmap(&mut merged, local);
        Ok(merged)
    }
}

fn parse_cmap_program(
    content: &[u8],
    kind: CMapKind,
    what: &str,
    remaining: &mut u64,
) -> crate::Result<ParsedCMap> {
    let mut reader = CMapReader::new(content, what);
    let mut cmap = ParsedCMap::default();
    let mut section: Option<CMapSection> = None;
    let mut previous_word: Option<&[u8]> = None;
    while let Some(token) = reader.next()? {
        // `/CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) >>` tells the
        // font decoder which Adobe CID collection a CMap belongs to. Only the
        // two strings matter; flag them before `previous_word` is reset.
        if let CMapToken::Literal(value) = &token
            && let Some(previous) = previous_word
            && matches!(previous, b"/Registry" | b"/Ordering")
            && value.len() <= 64
            && let Ok(decoded) = cmap_string_bytes(CMapToken::Literal(*value), what)
        {
            *remaining = remaining
                .checked_sub(decoded.len() as u64)
                .ok_or(FontMappingLimitExceeded)?;
            if previous == b"/Registry" {
                cmap.registry.get_or_insert(decoded);
            } else {
                cmap.ordering.get_or_insert(decoded);
            }
        }
        if let CMapToken::Word(word) = &token {
            let word = *word;
            if word == b"usecmap" {
                anyhow::ensure!(section.is_none(), "{what} has an invalid mapping entry");
                let name = previous_word
                    .filter(|word| word.starts_with(b"/"))
                    .map(|word| &word[1..])
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("{what} usecmap requires a /Name operand"))?;
                let cost = name.len() as u64;
                *remaining = remaining
                    .checked_sub(cost)
                    .ok_or(FontMappingLimitExceeded)?;
                cmap.base_names.push(name.to_vec());
                previous_word = None;
                continue;
            }
            previous_word = Some(word);
        } else {
            previous_word = None;
        }
        match token {
            CMapToken::Word(b"begincodespacerange") => {
                anyhow::ensure!(section.is_none(), "{what} has nested mapping sections");
                section = Some(CMapSection::Codespace);
            }
            CMapToken::Word(b"endcodespacerange") => {
                anyhow::ensure!(
                    section == Some(CMapSection::Codespace),
                    "{what} has an unexpected endcodespacerange"
                );
                section = None;
            }
            CMapToken::Word(b"beginbfchar") if kind == CMapKind::Unicode => {
                anyhow::ensure!(section.is_none(), "{what} has nested mapping sections");
                section = Some(CMapSection::BfChar);
            }
            CMapToken::Word(b"endbfchar") if kind == CMapKind::Unicode => {
                anyhow::ensure!(
                    section == Some(CMapSection::BfChar),
                    "{what} has an unexpected endbfchar"
                );
                section = None;
            }
            CMapToken::Word(b"beginbfrange") if kind == CMapKind::Unicode => {
                anyhow::ensure!(section.is_none(), "{what} has nested mapping sections");
                section = Some(CMapSection::BfRange);
            }
            CMapToken::Word(b"endbfrange") if kind == CMapKind::Unicode => {
                anyhow::ensure!(
                    section == Some(CMapSection::BfRange),
                    "{what} has an unexpected endbfrange"
                );
                section = None;
            }
            CMapToken::Word(b"begincidchar") if kind == CMapKind::Encoding => {
                anyhow::ensure!(section.is_none(), "{what} has nested mapping sections");
                section = Some(CMapSection::CidChar);
            }
            CMapToken::Word(b"endcidchar") if kind == CMapKind::Encoding => {
                anyhow::ensure!(
                    section == Some(CMapSection::CidChar),
                    "{what} has an unexpected endcidchar"
                );
                section = None;
            }
            CMapToken::Word(b"begincidrange") if kind == CMapKind::Encoding => {
                anyhow::ensure!(section.is_none(), "{what} has nested mapping sections");
                section = Some(CMapSection::CidRange);
            }
            CMapToken::Word(b"endcidrange") if kind == CMapKind::Encoding => {
                anyhow::ensure!(
                    section == Some(CMapSection::CidRange),
                    "{what} has an unexpected endcidrange"
                );
                section = None;
            }
            CMapToken::Word(b"endcmap") => break,
            source @ (CMapToken::Hex(_) | CMapToken::Literal(_))
                if section == Some(CMapSection::Codespace) =>
            {
                let start = cmap_string_bytes(source, what)?;
                let end = reader.string_bytes()?;
                cmap.codespaces.push(CodeSpaceRange::new(&start, &end, what)?);
            }
            source @ (CMapToken::Hex(_) | CMapToken::Literal(_))
                if section == Some(CMapSection::BfChar) =>
            {
                let bytes = cmap_string_bytes(source, what)?;
                let (value, width) = cmap_source_code(&bytes, what)?;
                let target = reader.string_bytes()?;
                insert_cmap_mapping(
                    &mut cmap.unicode,
                    CMapCode {
                        width: width as u8,
                        value,
                    },
                    cmap_unicode(&target, what)?,
                    remaining,
                )?;
            }
            source @ (CMapToken::Hex(_) | CMapToken::Literal(_))
                if section == Some(CMapSection::BfRange) =>
            {
                let (start, start_width) =
                    cmap_source_code(&cmap_string_bytes(source, what)?, what)?;
                let (end, end_width) = cmap_source_code(&reader.string_bytes()?, what)?;
                anyhow::ensure!(
                    start_width == end_width,
                    "{what} source range lengths do not match"
                );
                anyhow::ensure!(end >= start, "{what} has a descending source range");
                let count = u64::from(end) - u64::from(start) + 1;
                check_cmap_range_budget(count, *remaining)?;
                let width = start_width as u8;
                match reader.next()? {
                    Some(target @ (CMapToken::Hex(_) | CMapToken::Literal(_))) => {
                        let mut target = cmap_string_bytes(target, what)?;
                        for offset in 0..count {
                            let code = CMapCode {
                                width,
                                value: start + offset as u32,
                            };
                            insert_cmap_mapping(
                                &mut cmap.unicode,
                                code,
                                cmap_unicode(&target, what)?,
                                remaining,
                            )?;
                            if offset + 1 < count {
                                anyhow::ensure!(
                                    increment_cmap_bytes(&mut target),
                                    "{what} destination range overflows"
                                );
                            }
                        }
                    }
                    Some(CMapToken::ArrayStart) => {
                        for offset in 0..count {
                            let target = reader.string_bytes()?;
                            let code = CMapCode {
                                width,
                                value: start + offset as u32,
                            };
                            insert_cmap_mapping(
                                &mut cmap.unicode,
                                code,
                                cmap_unicode(&target, what)?,
                                remaining,
                            )?;
                        }
                        anyhow::ensure!(
                            reader.next()? == Some(CMapToken::ArrayEnd),
                            "{what} range array length does not match its source range"
                        );
                    }
                    _ => anyhow::bail!("{what} range requires a hex string or array"),
                }
            }
            source @ (CMapToken::Hex(_) | CMapToken::Literal(_))
                if section == Some(CMapSection::CidChar) =>
            {
                let bytes = cmap_string_bytes(source, what)?;
                let (value, width) = cmap_source_code(&bytes, what)?;
                let cid = match reader.next()? {
                    Some(CMapToken::Word(word)) => cmap_cid(word, what)?,
                    _ => anyhow::bail!("{what} cidchar requires an integer CID"),
                };
                insert_cid_mapping(
                    &mut cmap.cids,
                    CMapCode {
                        width: width as u8,
                        value,
                    },
                    cid,
                    remaining,
                )?;
            }
            source @ (CMapToken::Hex(_) | CMapToken::Literal(_))
                if section == Some(CMapSection::CidRange) =>
            {
                let (start, start_width) =
                    cmap_source_code(&cmap_string_bytes(source, what)?, what)?;
                let (end, end_width) = cmap_source_code(&reader.string_bytes()?, what)?;
                anyhow::ensure!(
                    start_width == end_width,
                    "{what} source range lengths do not match"
                );
                anyhow::ensure!(end >= start, "{what} has a descending source range");
                let cid = match reader.next()? {
                    Some(CMapToken::Word(word)) => cmap_cid(word, what)?,
                    _ => anyhow::bail!("{what} cidrange requires an integer starting CID"),
                };
                let count = u64::from(end) - u64::from(start) + 1;
                anyhow::ensure!(
                    u64::from(cid) + count - 1 <= u64::from(u16::MAX),
                    "{what} CID range overflows"
                );
                check_cmap_range_budget(count, *remaining)?;
                for offset in 0..count {
                    let code = CMapCode {
                        width: start_width as u8,
                        value: start + offset as u32,
                    };
                    insert_cid_mapping(
                        &mut cmap.cids,
                        code,
                        cid + offset as u16,
                        remaining,
                    )?;
                }
            }
            _ if section.is_some() => anyhow::bail!("{what} has an invalid mapping entry"),
            _ => {}
        }
    }
    anyhow::ensure!(section.is_none(), "{what} has an unterminated mapping section");
    Ok(cmap)
}





fn cmap_string_bytes(token: CMapToken<'_>, what: &str) -> crate::Result<Vec<u8>> {
    match token {
        CMapToken::Hex(value) => decode_cmap_hex(value, what),
        CMapToken::Literal(value) => {
            let mut bytes = Vec::new();
            let mut offset = 0;
            while offset < value.len() {
                let byte = value[offset];
                offset += 1;
                if byte == b'\\' {
                    let escaped = *value.get(offset).ok_or_else(|| {
                        anyhow::anyhow!("{what} has an incomplete literal escape")
                    })?;
                    offset += 1;
                    match escaped {
                        b'n' => bytes.push(b'\n'),
                        b'r' => bytes.push(b'\r'),
                        b't' => bytes.push(b'\t'),
                        b'b' => bytes.push(8),
                        b'f' => bytes.push(12),
                        b'\n' => {}
                        b'\r' => {
                            if value.get(offset) == Some(&b'\n') {
                                offset += 1;
                            }
                        }
                        b'0'..=b'7' => {
                            let mut octal = u16::from(escaped - b'0');
                            let mut digits = 1;
                            while digits < 3
                                && value
                                    .get(offset)
                                    .is_some_and(|byte| matches!(*byte, b'0'..=b'7'))
                            {
                                octal = octal * 8 + u16::from(value[offset] - b'0');
                                offset += 1;
                                digits += 1;
                            }
                            bytes.push(octal as u8);
                        }
                        other => bytes.push(other),
                    }
                } else if byte == b'\r' {
                    bytes.push(b'\n');
                    if value.get(offset) == Some(&b'\n') {
                        offset += 1;
                    }
                } else {
                    bytes.push(byte);
                }
            }
            Ok(bytes)
        }
        _ => anyhow::bail!("{what} mapping requires a byte string"),
    }
}

fn decode_cmap_hex(value: &[u8], what: &str) -> crate::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut high = None;
    for byte in value.iter().copied().filter(|byte| !cmap_whitespace(*byte)) {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => anyhow::bail!("{what} contains an invalid hex digit"),
        };
        if let Some(high) = high.take() {
            bytes.push(high * 16 + digit);
        } else {
            high = Some(digit);
        }
    }
    if let Some(high) = high {
        bytes.push(high * 16);
    }
    Ok(bytes)
}

fn cmap_unicode(bytes: &[u8], what: &str) -> crate::Result<String> {
    anyhow::ensure!(
        bytes.len().is_multiple_of(2),
        "{what} destination is not UTF-16BE"
    );
    char::decode_utf16(
        bytes
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]])),
    )
    .collect::<std::result::Result<String, _>>()
    .map_err(|error| anyhow::anyhow!("{what} destination contains invalid UTF-16: {error}"))
}

fn increment_cmap_bytes(bytes: &mut [u8]) -> bool {
    for byte in bytes.iter_mut().rev() {
        if *byte != u8::MAX {
            *byte += 1;
            return true;
        }
        *byte = 0;
    }
    false
}


