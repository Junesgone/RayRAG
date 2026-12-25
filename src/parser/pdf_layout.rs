//! Built-in, model-free PDF layout heuristics.
//!
//! RAGFlow's `RAGFlowPdfParser` relies on a layout model for title/table/figure
//! blocks. When no layout-capable OCR client is configured, RayRAG still wants
//! verifiable structure from the positioned text layer. This module derives:
//!
//! * **tables** from aligned multi-cell rows: consecutive lines that each split
//!   into at least two horizontal cells (wide gaps between text runs) and share
//!   at least two column x positions;
//! * **figures** from painted Image XObject regions: an image with a nearby
//!   `Figure N`/`Fig. N`/`图 N` caption, or an image region large enough
//!   relative to the page.
//!
//! Detected tables/figures become upstream-typed sections
//! (`<!--TABLE_START-->` / `<!--IMAGE_START-->`) carrying the same position
//! tags as layout-OCR blocks, so the chunker and the PDF media-enrichment
//! pipeline consume them exactly like PaddleOCR layout blocks. Documents
//! without detectable structure return `None` and keep the historical
//! positioned-text output unchanged (clear fallback log included).

use crate::parser::pdf_render::BBox;
use crate::parser::pdf_text::PositionedLine;
use regex::Regex;
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

/// Minimum side length (PDF points) for an uncaptioned image region to count
/// as a figure; small logos/icons and decorative images are ignored.
const MIN_FIGURE_SIDE: f64 = 48.0;
/// Minimum fraction of the page area for an uncaptioned figure region.
const MIN_FIGURE_AREA_RATIO: f64 = 0.04;
/// Maximum vertical distance between a figure caption and its image.
const FIGURE_CAPTION_DISTANCE: f64 = 90.0;
/// Column start positions within this distance align two table rows.
const TABLE_COLUMN_TOLERANCE: f64 = 12.0;
/// Neighbouring image XObjects closer than this are merged into one figure.
const IMAGE_MERGE_GAP: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Table,
    Figure,
}

/// One detected structural section with the 0-based indices of the text lines
/// it consumes out of the positioned flow.
#[derive(Debug, Clone)]
struct StructuralBlock {
    page: usize,
    kind: BlockKind,
    bbox: BBox,
    body: String,
    line_indices: Vec<usize>,
}

/// Render detected table/figure structure for the built-in (no layout model)
/// PDF path. Returns `None` when nothing was detected so the caller keeps the
/// exact historical `tagged_content` output.
pub(crate) fn render_builtin_layout(
    name: &str,
    lines: &[PositionedLine],
    image_boxes: &BTreeMap<u32, Vec<BBox>>,
    page_sizes: &BTreeMap<u32, (f64, f64)>,
    ocr_pages: &HashSet<u32>,
) -> Option<String> {
    if lines.is_empty() && image_boxes.is_empty() {
        tracing::info!(
            %name,
            "Built-in PDF layout heuristics found no text or image regions; keeping the positioned text layer"
        );
        return None;
    }
    let mut blocks = detect_tables(lines);
    let table_lines: HashSet<usize> = blocks
        .iter()
        .flat_map(|block| block.line_indices.iter().copied())
        .collect();
    blocks.extend(detect_figures(
        lines,
        image_boxes,
        page_sizes,
        &table_lines,
        ocr_pages,
    ));
    if blocks.is_empty() {
        tracing::info!(
            %name,
            "Built-in PDF layout heuristics found no table/figure structure; keeping the positioned text layer"
        );
        return None;
    }
    blocks.sort_by(|left, right| {
        left.page
            .cmp(&right.page)
            .then(
                left.bbox
                    .top
                    .partial_cmp(&right.bbox.top)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    let tables = blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Table)
        .count();
    let figures = blocks.len() - tables;
    tracing::info!(
        %name,
        tables,
        figures,
        "Built-in PDF layout heuristics detected structured table/figure sections (no layout model configured)"
    );
    Some(assemble(lines, &blocks))
}

fn lines_by_page(lines: &[PositionedLine]) -> BTreeMap<usize, Vec<usize>> {
    let mut pages: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, line) in lines.iter().enumerate() {
        pages.entry(line.page).or_default().push(index);
    }
    pages
}

fn line_bbox(line: &PositionedLine) -> BBox {
    BBox::new(line.x0, line.x1, line.top, line.bottom)
}

fn union_bbox(items: impl IntoIterator<Item = BBox>) -> BBox {
    let mut iter = items.into_iter();
    let Some(first) = iter.next() else {
        return BBox::new(0.0, 0.0, 0.0, 0.0);
    };
    iter.fold(first, |acc, bbox| BBox {
        x0: acc.x0.min(bbox.x0),
        x1: acc.x1.max(bbox.x1),
        top: acc.top.min(bbox.top),
        bottom: acc.bottom.max(bbox.bottom),
    })
}

fn detect_tables(lines: &[PositionedLine]) -> Vec<StructuralBlock> {
    let mut blocks = Vec::new();
    for (page, indices) in lines_by_page(lines) {
        let mut position = 0;
        while position < indices.len() {
            let first = &lines[indices[position]];
            if first.cells.len() < 2 {
                position += 1;
                continue;
            }
            let mut row_positions = vec![position];
            let mut next = position + 1;
            while next < indices.len() {
                let previous = &lines[indices[*row_positions.last().expect("row")]];
                let current = &lines[indices[next]];
                if current.cells.len() < 2 {
                    break;
                }
                let height = (previous.bottom - previous.top)
                    .max(current.bottom - current.top)
                    .max(8.0);
                let vertical_gap = current.top - previous.bottom;
                if current.top <= previous.top + 1.0 || vertical_gap > (height * 2.5).max(24.0) {
                    break;
                }
                row_positions.push(next);
                next += 1;
            }
            let rows: Vec<&PositionedLine> = row_positions
                .iter()
                .map(|position| &lines[indices[*position]])
                .collect();
            if rows.len() >= 2 && table_rows_aligned(&rows) {
                let line_indices: Vec<usize> = row_positions
                    .iter()
                    .map(|position| indices[*position])
                    .collect();
                let bbox = union_bbox(line_indices.iter().map(|index| line_bbox(&lines[*index])));
                let cell_rows: Vec<Vec<&str>> = rows
                    .iter()
                    .map(|line| {
                        line.cells
                            .iter()
                            .map(|cell| cell.text.trim())
                            .filter(|text| !text.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let columns = cell_rows.iter().map(Vec::len).max().unwrap_or(0);
                let body = render_table_rows(&cell_rows, columns);
                blocks.push(StructuralBlock {
                    page,
                    kind: BlockKind::Table,
                    bbox,
                    body,
                    line_indices,
                });
                position = next;
            } else {
                position += 1;
            }
        }
    }
    blocks
}

fn table_rows_aligned(rows: &[&PositionedLine]) -> bool {
    let mut columns: Vec<f64> = Vec::new();
    for row in rows {
        for cell in &row.cells {
            if !columns
                .iter()
                .any(|column| (column - cell.x0).abs() <= TABLE_COLUMN_TOLERANCE)
            {
                columns.push(cell.x0);
            }
        }
    }
    let aligned_columns = columns
        .iter()
        .filter(|column| {
            rows.iter()
                .filter(|row| {
                    row.cells
                        .iter()
                        .any(|cell| (cell.x0 - **column).abs() <= TABLE_COLUMN_TOLERANCE)
                })
                .count()
                >= 2
        })
        .count();
    aligned_columns >= 2
}

/// Render aligned text cells as a markdown table with a header separator so
/// the section body stays readable and downstream markdown consumers can parse
/// it. Cell counts are padded to the widest row.
fn render_table_rows(rows: &[Vec<&str>], columns: usize) -> String {
    let mut body = String::new();
    for (index, cells) in rows.iter().enumerate() {
        if index == 1 {
            body.push('|');
            for _ in 0..columns {
                body.push_str(" --- |");
            }
            body.push('\n');
        }
        body.push('|');
        for column in 0..columns {
            let text = cells.get(column).copied().unwrap_or("");
            body.push_str(&format!(" {text} |"));
        }
        body.push('\n');
    }
    body.trim_end().to_owned()
}

fn figure_caption_regex() -> &'static Regex {
    static CAPTION: OnceLock<Regex> = OnceLock::new();
    CAPTION.get_or_init(|| {
        Regex::new(r"(?i)^\s*\(?(figure|fig\.?|figura|chart|diagram|image|picture|图|图表|图片)\s*[0-9一二三四五六七八九十]+")
            .expect("figure caption regex is valid")
    })
}

fn merge_image_boxes(boxes: &[BBox]) -> Vec<BBox> {
    let mut sorted: Vec<BBox> = boxes
        .iter()
        .copied()
        .filter(|bbox| bbox.is_finite() && bbox.x1 > bbox.x0 && bbox.bottom > bbox.top)
        .collect();
    sorted.sort_by(|left, right| {
        left.top
            .partial_cmp(&right.top)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                left.x0
                    .partial_cmp(&right.x0)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    let mut merged: Vec<BBox> = Vec::new();
    for bbox in sorted {
        let mut current = bbox;
        let mut kept = Vec::new();
        for existing in merged.drain(..) {
            let horizontal_overlap =
                current.x0 < existing.x1 + IMAGE_MERGE_GAP && existing.x0 < current.x1 + IMAGE_MERGE_GAP;
            let vertical_gap = if current.top > existing.bottom {
                current.top - existing.bottom
            } else if existing.top > current.bottom {
                existing.top - current.bottom
            } else {
                0.0
            };
            if horizontal_overlap && vertical_gap <= IMAGE_MERGE_GAP {
                current = union_bbox([existing, current]);
            } else {
                kept.push(existing);
            }
        }
        merged = kept;
        merged.push(current);
    }
    merged.sort_by(|left, right| {
        left.top
            .partial_cmp(&right.top)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    merged
}

fn detect_figures(
    lines: &[PositionedLine],
    image_boxes: &BTreeMap<u32, Vec<BBox>>,
    page_sizes: &BTreeMap<u32, (f64, f64)>,
    table_lines: &HashSet<usize>,
    ocr_pages: &HashSet<u32>,
) -> Vec<StructuralBlock> {
    let mut blocks = Vec::new();
    let lines_on_page = lines_by_page(lines);
    let caption = figure_caption_regex();
    let mut pages: Vec<u32> = image_boxes.keys().copied().collect();
    pages.sort_unstable();
    pages.dedup();
    for page_number in pages {
        let Some(boxes) = image_boxes.get(&page_number) else {
            continue;
        };
        let page = page_number as usize;
        let page_lines = lines_on_page.get(&page).cloned().unwrap_or_default();
        // A page that carries only a raster and was already OCR'd contributes
        // its OCR text; tagging the page raster as a figure would emit a
        // duplicate `[Figure]` placeholder and wrap the OCR body in an image
        // section. Text-bearing (hybrid) pages keep figure detection.
        if page_lines.is_empty() && ocr_pages.contains(&page_number) {
            continue;
        }
        let page_area = page_sizes
            .get(&page_number)
            .map(|(width, height)| width * height)
            .filter(|area| *area > 0.0)
            .unwrap_or(0.0);
        let mut used_captions: HashSet<usize> = HashSet::new();
        for image_box in merge_image_boxes(boxes) {
            let width = image_box.x1 - image_box.x0;
            let height = image_box.bottom - image_box.top;
            let large_image = width >= MIN_FIGURE_SIDE
                && height >= MIN_FIGURE_SIDE
                && (page_area <= 0.0 || (width * height) / page_area >= MIN_FIGURE_AREA_RATIO);
            let mut best_caption: Option<(usize, f64)> = None;
            for &index in &page_lines {
                if table_lines.contains(&index) || used_captions.contains(&index) {
                    continue;
                }
                let line = &lines[index];
                if !caption.is_match(line.text.trim()) {
                    continue;
                }
                if line.x1 < image_box.x0 || line.x0 > image_box.x1 {
                    continue;
                }
                let distance = if line.top >= image_box.bottom {
                    line.top - image_box.bottom
                } else if line.bottom <= image_box.top {
                    image_box.top - line.bottom
                } else {
                    0.0
                };
                if distance <= FIGURE_CAPTION_DISTANCE
                    && best_caption.is_none_or(|(_, best)| distance < best)
                {
                    best_caption = Some((index, distance));
                }
            }
            if !large_image && best_caption.is_none() {
                continue;
            }
            let mut bbox = image_box;
            let mut line_indices = Vec::new();
            let body = if let Some((index, _)) = best_caption {
                used_captions.insert(index);
                let line = &lines[index];
                bbox = union_bbox([bbox, line_bbox(line)]);
                line_indices.push(index);
                line.text.trim().to_owned()
            } else {
                "[Figure]".to_owned()
            };
            blocks.push(StructuralBlock {
                page,
                kind: BlockKind::Figure,
                bbox,
                body,
                line_indices,
            });
        }
    }
    blocks
}

fn render_block(block: &StructuralBlock) -> String {
    let tag = format!(
        "@@{}\t{:.1}\t{:.1}\t{:.1}\t{:.1}##",
        block.page,
        block.bbox.x0.max(0.0),
        block.bbox.x1.max(0.0),
        block.bbox.top.max(0.0),
        block.bbox.bottom.max(0.0),
    );
    match block.kind {
        BlockKind::Table => format!(
            "<!--TABLE_START-->\n{}\n{}\n<!--TABLE_END-->",
            block.body.trim_end(),
            tag
        ),
        BlockKind::Figure => format!(
            "<!--IMAGE_START-->\n{}\n{}\n<!--IMAGE_END-->",
            block.body.trim(),
            tag
        ),
    }
}

fn assemble(lines: &[PositionedLine], blocks: &[StructuralBlock]) -> String {
    let mut blocks_by_page: BTreeMap<usize, Vec<&StructuralBlock>> = BTreeMap::new();
    for block in blocks {
        blocks_by_page.entry(block.page).or_default().push(block);
    }
    let mut consumed: HashSet<usize> = HashSet::new();
    for block in blocks {
        consumed.extend(block.line_indices.iter().copied());
    }
    let line_pages = lines_by_page(lines);
    let mut pages: Vec<usize> = line_pages
        .keys()
        .chain(blocks_by_page.keys())
        .copied()
        .collect();
    pages.sort_unstable();
    pages.dedup();
    let mut chunks: Vec<String> = Vec::new();
    let mut pending_flow: Vec<PositionedLine> = Vec::new();
    for page in pages {
        let indices = line_pages.get(&page).cloned().unwrap_or_default();
        if let Some(page_blocks) = blocks_by_page.get(&page) {
            flush_flow(&mut pending_flow, &mut chunks);
            enum Item<'a> {
                Flow(&'a PositionedLine),
                Block(&'a StructuralBlock),
            }
            let mut items: Vec<(f64, usize, Item)> = Vec::new();
            let mut order = 0usize;
            for index in indices {
                if consumed.contains(&index) {
                    continue;
                }
                let line = &lines[index];
                items.push((line.top, order, Item::Flow(line)));
                order += 1;
            }
            for block in page_blocks {
                items.push((block.bbox.top, order, Item::Block(block)));
                order += 1;
            }
            items.sort_by(|left, right| {
                left.0
                    .partial_cmp(&right.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(left.1.cmp(&right.1))
            });
            let mut flow_segment: Vec<PositionedLine> = Vec::new();
            for (_, _, item) in items {
                match item {
                    Item::Flow(line) => flow_segment.push(line.clone()),
                    Item::Block(block) => {
                        flush_flow(&mut flow_segment, &mut chunks);
                        chunks.push(render_block(block));
                    }
                }
            }
            flush_flow(&mut flow_segment, &mut chunks);
        } else {
            for index in indices {
                if !consumed.contains(&index) {
                    pending_flow.push(lines[index].clone());
                }
            }
        }
    }
    flush_flow(&mut pending_flow, &mut chunks);
    chunks.join("\n")
}

fn flush_flow(pending: &mut Vec<PositionedLine>, chunks: &mut Vec<String>) {
    if pending.is_empty() {
        return;
    }
    let text = crate::parser::pdf_text::tagged_content(pending);
    if !text.trim().is_empty() {
        chunks.push(text);
    }
    pending.clear();
}


