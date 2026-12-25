//! Local PDF page rendering and figure cropping.
//!
//! RAGFlow's PDF-backed parsers render every page to a raster with pdfplumber
//! (`pdf_parser.py::__images__`, Docling, MinerU, Mistral OCR, SoMark) and crop
//! figure/table regions out of those rasters (`crop` / `cropout_docling_table`).
//! RayRAG keeps its text and page-box extraction pure Rust (see [`super::pdf_text`]);
//! rasterising PDF pages needs a renderer, so this module shells out to
//! Ghostscript's `png16m` device when `gs` is installed.
//!
//! Rendering is best-effort for parser enrichment:
//! * [`PdfRenderer::check`] and [`PdfRenderer::render_pages`] return an
//!   actionable error (how to install Ghostscript or set `RAYRAG_GS_BIN`) when
//!   the tool is missing or fails;
//! * callers log a warning and keep their caption/text-only fallback instead of
//!   failing the document.
//!
//! Coordinates follow the `@@page\tx0\tx1\ttop\tbott##` convention used by
//! position tags: PDF points (72 per inch) with `top` measured down from the
//! top edge of the displayed (CropBox, rotation-applied) page. Rendering at
//! `dpi` therefore scales points into pixels by `zoom = dpi / 72`.

use crate::Result;
use anyhow::{Context, anyhow, bail};
use regex::Regex;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// PDF points per inch — the coordinate space of position tags.
pub const POINTS_PER_INCH: f64 = 72.0;
/// `RAGFlowPdfParser.__call__` renders pages at `zoomin=3` (216 DPI) before OCR.
pub const OCR_RENDER_DPI: u32 = 216;
/// Docling/MinerU/Mistral OCR/SoMark render page images at `zoomin=1` (72 DPI),
/// so their position-tag coordinates equal rendered pixels.
pub const CROP_RENDER_DPI: u32 = 72;
/// Environment override for the Ghostscript executable (`gs` on PATH otherwise).
pub const GS_BIN_ENV: &str = "RAYRAG_GS_BIN";
/// Environment override for the directories searched for Adobe CMap files.
/// Accepts one or more platform-joined paths (like `PATH`).
pub const GS_CMAP_DIR_ENV: &str = "RAYRAG_GS_CMAP_DIR";
/// Per-invocation rendering timeout.
pub const DEFAULT_RENDER_TIMEOUT: Duration = Duration::from_secs(120);
/// Upper DPI bound; higher values can allocate hundreds of megabytes per page.
pub const MAX_RENDER_DPI: u32 = 600;
/// Maximum pages rendered by one call.
pub const MAX_PAGES_PER_CALL: usize = 1000;
/// Maximum pixels accepted for one rendered page (50 megapixels).
pub const MAX_PIXELS_PER_PAGE: u64 = 50_000_000;
/// Maximum PNG bytes read back for one rendered page.
pub const MAX_PNG_BYTES: u64 = 64 << 20;
/// Pages rendered per streaming batch so page rasters are processed and
/// released promptly instead of keeping every full-page PNG resident.
pub const RENDER_BATCH_PAGES: usize = 8;
/// Upper bound for a single [`PdfRenderSession::render_batch`] call.
pub const MAX_RENDER_BATCH_PAGES: usize = 16;
/// Environment override for the cumulative encoded-PNG byte budget of one
/// document render session.
pub const RENDER_BUDGET_BYTES_ENV: &str = "RAYRAG_PDF_RENDER_BUDGET_BYTES";
/// Default cumulative encoded-PNG byte budget (512 MiB) per document render.
pub const DEFAULT_RENDER_BUDGET_BYTES: u64 = 512 << 20;

const MAX_DECODE_ALLOC: u64 = 512 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 16_384;
const MAX_STDERR_BYTES: u64 = 4096;

/// A locally rendered PDF page (`png16m` PNG, RGB 8-bit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPage {
    /// 0-based page index in the source document.
    pub page_index: usize,
    /// Encoded PNG bytes.
    pub png: Vec<u8>,
    /// Decoded pixel width.
    pub width: u32,
    /// Decoded pixel height.
    pub height: u32,
}

/// Cumulative page and byte budget for one document's page rendering.
///
/// The renderer holds at most one streaming batch of rasters at a time; this
/// budget additionally caps how many pages and how many encoded PNG bytes a
/// whole document may render across batches. Exhaustion is an error with
/// remediation guidance so callers can fall back explicitly instead of
/// silently retaining unbounded page images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderBudget {
    pub max_pages: usize,
    pub max_bytes: u64,
    pub pages_rendered: usize,
    pub bytes_rendered: u64,
}

impl RenderBudget {
    pub fn new(max_pages: usize, max_bytes: u64) -> Self {
        Self {
            max_pages,
            max_bytes,
            pages_rendered: 0,
            bytes_rendered: 0,
        }
    }

    /// Read the byte budget from `RAYRAG_PDF_RENDER_BUDGET_BYTES` when set to
    /// a positive integer; otherwise use [`DEFAULT_RENDER_BUDGET_BYTES`].
    pub fn from_env(max_pages: usize) -> Self {
        let max_bytes = std::env::var(RENDER_BUDGET_BYTES_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_RENDER_BUDGET_BYTES);
        Self::new(max_pages, max_bytes)
    }

    pub fn remaining_pages(&self) -> usize {
        self.max_pages.saturating_sub(self.pages_rendered)
    }

    pub fn remaining_bytes(&self) -> u64 {
        self.max_bytes.saturating_sub(self.bytes_rendered)
    }

    /// Account for rendered pages, refusing to exceed either budget.
    pub fn charge(&mut self, pages: usize, bytes: u64) -> Result<()> {
        let next_pages = self.pages_rendered.saturating_add(pages);
        let next_bytes = self.bytes_rendered.saturating_add(bytes);
        if next_pages > self.max_pages || next_bytes > self.max_bytes {
            bail!(
                "PDF rendering exceeded the document render budget ({} page(s), {} MiB of PNG data); this render would reach {} page(s), {} MiB (already rendered {} page(s), {} MiB). Raise {} (currently {} MiB) or lower the render DPI, split the PDF, then reparse. PDF 渲染超出累计预算，请提高 {} 或降低渲染 DPI 后重新解析。",
                self.max_pages,
                self.max_bytes >> 20,
                next_pages,
                next_bytes >> 20,
                self.pages_rendered,
                self.bytes_rendered >> 20,
                RENDER_BUDGET_BYTES_ENV,
                self.max_bytes >> 20,
                RENDER_BUDGET_BYTES_ENV,
            );
        }
        self.pages_rendered = next_pages;
        self.bytes_rendered = next_bytes;
        Ok(())
    }
}

impl RenderedPage {
    /// Crop a region (PDF points, top-left origin) out of this page and return
    /// the crop as PNG bytes. `zoom` is `dpi / 72` for the page's render DPI.
    pub fn crop(&self, bbox: &BBox, zoom: f64) -> Result<Vec<u8>> {
        crop_png(&self.png, bbox, zoom)
    }

    /// Paint the given glyph regions (PDF points, top-left origin) white over
    /// this rendered page and return the result as PNG bytes. Hybrid OCR uses
    /// this to clip the already-extracted text layer out of the raster so the
    /// OCR pass only reads image content the text layer does not cover.
    pub fn clip_glyphs(&self, glyphs: &[BBox], zoom: f64) -> Result<Vec<u8>> {
        clip_png_glyphs(&self.png, glyphs, zoom)
    }
}

/// A rectangle in PDF points: `x0..x1` horizontally and `top..bottom` measured
/// down from the top edge of the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BBox {
    pub x0: f64,
    pub x1: f64,
    pub top: f64,
    pub bottom: f64,
}

impl BBox {
    /// Normalise diagonal corners the way upstream pdfplumber boxes are
    /// normalised (`x0 <= x1`, `top <= bottom`).
    pub fn new(x0: f64, x1: f64, top: f64, bottom: f64) -> Self {
        let (x0, x1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let (top, bottom) = if top <= bottom { (top, bottom) } else { (bottom, top) };
        Self { x0, x1, top, bottom }
    }

    /// True when every coordinate is finite.
    pub fn is_finite(&self) -> bool {
        self.x0.is_finite() && self.x1.is_finite() && self.top.is_finite() && self.bottom.is_finite()
    }
}

/// One position parsed from an `@@page\tx0\tx1\ttop\tbott##` tag.
#[derive(Debug, Clone, PartialEq)]
pub struct TagPosition {
    /// 0-based page endpoints, mirroring upstream `extract_positions`
    /// (`[int(p) - 1 for p in pn.split("-")]`): a single page yields one entry,
    /// a `start-end` range yields the two endpoints.
    pub pages: Vec<usize>,
    /// Region in 72-DPI page points.
    pub bbox: BBox,
}

impl TagPosition {
    /// 0-based first page of the position, if any.
    pub fn first_page(&self) -> Option<usize> {
        self.pages.first().copied()
    }
}

/// Extract every position tag from `text`, mirroring upstream
/// `RAGFlowPdfParser.extract_positions`: regex `@@[0-9-]+\t[0-9.\t]+##`,
/// coordinates ordered `left, right, top, bottom`.
pub fn extract_positions(text: &str) -> Vec<TagPosition> {
    static TAG: OnceLock<Regex> = OnceLock::new();
    let regex = TAG.get_or_init(|| {
        Regex::new(r"@@([0-9-]+)\t([0-9.]+)\t([0-9.]+)\t([0-9.]+)\t([0-9.]+)##")
            .expect("position tag regex is valid")
    });
    let mut positions = Vec::new();
    for captures in regex.captures_iter(text) {
        let pages: Vec<usize> = captures[1]
            .split('-')
            .filter_map(|part| part.parse::<usize>().ok())
            .filter(|page| *page > 0)
            .map(|page| page - 1)
            .collect();
        let Some(x0) = captures[2].parse::<f64>().ok() else { continue };
        let Some(x1) = captures[3].parse::<f64>().ok() else { continue };
        let Some(top) = captures[4].parse::<f64>().ok() else { continue };
        let Some(bottom) = captures[5].parse::<f64>().ok() else { continue };
        if pages.is_empty() {
            continue;
        }
        let bbox = BBox::new(x0, x1, top, bottom);
        if bbox.is_finite() {
            positions.push(TagPosition { pages, bbox });
        }
    }
    positions
}

/// Directories searched for Ghostscript/Adobe predefined CMap resources.
///
/// `RAYRAG_GS_CMAP_DIR` wins when set to a non-empty path list; otherwise the
/// standard Ghostscript resource locations are probed, including versioned
/// `share/ghostscript/<version>/Resource/CMap` trees (newest version first).
/// Only existing directories are returned. An empty list means callers keep
/// their built-in CMap fallback and never require Ghostscript at runtime.
pub(crate) fn ghostscript_cmap_dirs() -> Vec<PathBuf> {
    if let Some(dirs) = cmap_dirs_from_env_value(std::env::var_os(GS_CMAP_DIR_ENV).as_deref()) {
        return dirs;
    }
    default_cmap_dirs()
}

fn cmap_dirs_from_env_value(value: Option<&std::ffi::OsStr>) -> Option<Vec<PathBuf>> {
    let value = value?;
    let dirs: Vec<PathBuf> = std::env::split_paths(value)
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    (!dirs.is_empty()).then_some(dirs)
}

fn default_cmap_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |path: PathBuf| {
        if path.is_dir() && !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    let mut roots: Vec<PathBuf> = vec![
        PathBuf::from("/usr/share/ghostscript"),
        PathBuf::from("/usr/local/share/ghostscript"),
        PathBuf::from("/opt/homebrew/share/ghostscript"),
        PathBuf::from("/home/linuxbrew/.linuxbrew/share/ghostscript"),
    ];
    // `RAYRAG_GS_BIN=/opt/gs/bin/gs` implies `/opt/gs/share/ghostscript`.
    if let Some(binary) = std::env::var_os(GS_BIN_ENV) {
        if let Some(prefix) = PathBuf::from(binary).parent().and_then(Path::parent) {
            let root = prefix.join("share").join("ghostscript");
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    for root in roots {
        collect_versioned_cmap_dirs(&root, &mut push);
        push(root.join("Resource").join("CMap"));
        push(root.join("CMap"));
    }
    // Debian/Ubuntu stores the shared CMap tree directly under /var/lib.
    push(PathBuf::from("/var/lib/ghostscript/CMap"));
    dirs
}

fn collect_versioned_cmap_dirs<F: FnMut(PathBuf)>(root: &Path, push: &mut F) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut versions: Vec<(Vec<u64>, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let candidate = entry.path().join("Resource").join("CMap");
            candidate.is_dir().then(|| {
                (
                    version_sort_key(&entry.file_name().to_string_lossy()),
                    candidate,
                )
            })
        })
        .collect();
    // Newest Ghostscript version first; non-numeric directory names sort last.
    versions.sort_by(|left, right| right.0.cmp(&left.0));
    for (_, path) in versions {
        push(path);
    }
}

fn version_sort_key(name: &str) -> Vec<u64> {
    name.split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// Ghostscript-backed PDF page renderer.
#[derive(Debug, Clone)]
pub struct PdfRenderer {
    binary: Option<PathBuf>,
    timeout: Duration,
    max_pages: usize,
    max_pixels_per_page: u64,
    max_png_bytes: u64,
}

impl Default for PdfRenderer {
    fn default() -> Self {
        Self::from_env()
    }
}

impl PdfRenderer {
    /// Resolve `RAYRAG_GS_BIN` when set, otherwise fall back to `gs` on PATH.
    pub fn from_env() -> Self {
        let binary = std::env::var_os(GS_BIN_ENV)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty() && path.to_string_lossy().trim() != "");
        let mut renderer = Self::default_limits();
        renderer.binary = binary;
        renderer
    }

    fn default_limits() -> Self {
        Self {
            binary: None,
            timeout: DEFAULT_RENDER_TIMEOUT,
            max_pages: MAX_PAGES_PER_CALL,
            max_pixels_per_page: MAX_PIXELS_PER_PAGE,
            max_png_bytes: MAX_PNG_BYTES,
        }
    }

    /// Use an explicit executable instead of PATH/`RAYRAG_GS_BIN`.
    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        let mut renderer = Self::default_limits();
        renderer.binary = Some(binary.into());
        renderer
    }

    /// Override the per-call Ghostscript timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Executable path/name used for rendering.
    pub fn binary(&self) -> OsString {
        self.binary
            .clone()
            .map(OsString::from)
            .unwrap_or_else(|| OsString::from("gs"))
    }

    /// True when the configured Ghostscript executable can be spawned.
    pub fn available(&self) -> bool {
        self.check().is_ok()
    }

    /// Verify the renderer is installed; failures carry install/remediation
    /// guidance suitable for a warning or an OCR-path error.
    pub fn check(&self) -> Result<()> {
        let binary = self.binary();
        let output = Command::new(&binary)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output();
        match output {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "Ghostscript (`{}`) failed its version check ({}): {}. Reinstall Ghostscript or point RAYRAG_GS_BIN at a working gs executable.",
                    binary.to_string_lossy(),
                    output.status,
                    stderr.trim()
                )
            }
            Err(error) => Err(self.spawn_error(error)),
        }
    }

    fn spawn_error(&self, error: std::io::Error) -> anyhow::Error {
        let binary = self.binary().to_string_lossy().into_owned();
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow!(
                "PDF page rendering requires Ghostscript (`gs`), but `{binary}` could not be found. Install Ghostscript (for example `apt-get install ghostscript`; the Docker image ships it) or point RAYRAG_GS_BIN at the gs executable, then reparse. 本地 PDF 页面渲染需要 Ghostscript（gs），请安装 ghostscript 或设置 RAYRAG_GS_BIN 后重新解析。"
            )
        } else {
            anyhow!("Could not run Ghostscript (`{binary}`) for PDF page rendering: {error}")
        }
    }

    /// Render one 0-based page at `dpi`.
    pub fn render_page(&self, pdf: &[u8], page_index: usize, dpi: u32) -> Result<RenderedPage> {
        let mut pages = self.render_pages(pdf, &[page_index], dpi)?;
        pages.pop().ok_or_else(|| {
            anyhow!(
                "Ghostscript did not produce an image for PDF page {} at {dpi} DPI",
                page_index + 1
            )
        })
    }

    /// Render the selected 0-based pages at `dpi`, returning them in page order.
    ///
    /// Contiguous page runs are rendered in one Ghostscript invocation and
    /// written into a private temporary directory; per-page pixel and byte
    /// limits and the cumulative document budget are enforced before the
    /// images are handed to callers. Callers that OCR many pages should use a
    /// [`PdfRenderSession`] instead so only one batch of rasters is resident.
    pub fn render_pages(
        &self,
        pdf: &[u8],
        page_indices: &[usize],
        dpi: u32,
    ) -> Result<Vec<RenderedPage>> {
        validate_render_request(pdf, dpi)?;
        let requested = normalized_page_indices(page_indices);
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        if requested.len() > self.max_pages {
            bail!(
                "Cannot render {} PDF pages in one pass (limit {}); split the page range or raise the limit",
                requested.len(),
                self.max_pages
            );
        }
        self.check()?;
        let dir = tempfile::tempdir()
            .context("create temporary directory for PDF page rendering")?;
        let source = dir.path().join("source.pdf");
        std::fs::write(&source, pdf)
            .with_context(|| format!("write temporary PDF for rendering ({})", source.display()))?;
        let mut budget = RenderBudget::from_env(self.max_pages);
        self.render_pages_in_dir(&source, dir.path(), &requested, dpi, &mut budget, 0)
    }

    fn render_pages_in_dir(
        &self,
        source: &Path,
        dir: &Path,
        requested: &[usize],
        dpi: u32,
        budget: &mut RenderBudget,
        sequence: usize,
    ) -> Result<Vec<RenderedPage>> {
        let mut rendered = Vec::with_capacity(requested.len());
        let mut start = 0;
        while start < requested.len() {
            let mut end = start + 1;
            while end < requested.len() && requested[end] == requested[end - 1] + 1 {
                end += 1;
            }
            let run = &requested[start..end];
            let outputs = self.render_run(source, dir, run, dpi, sequence, start)?;
            for (offset, page_index) in run.iter().enumerate() {
                let png = read_limited_file(&outputs[offset], self.max_png_bytes)?;
                // The output PNG is fully read; release the temporary file as
                // soon as possible so a long render session does not retain
                // every page on disk either.
                let _ = std::fs::remove_file(&outputs[offset]);
                let (width, height) = png_dimensions(&png).with_context(|| {
                    format!("read rendered image for PDF page {}", page_index + 1)
                })?;
                if width == 0 || height == 0 {
                    bail!("Rendered PDF page {} is empty", page_index + 1);
                }
                let pixels = u64::from(width) * u64::from(height);
                if pixels > self.max_pixels_per_page {
                    bail!(
                        "Rendered PDF page {} is {width}x{height} pixels, above the {} megapixel safety limit; lower the render DPI or repair the PDF page box",
                        page_index + 1,
                        self.max_pixels_per_page / 1_000_000
                    );
                }
                budget.charge(1, png.len() as u64)?;
                rendered.push(RenderedPage {
                    page_index: *page_index,
                    png,
                    width,
                    height,
                });
            }
            start = end;
        }
        rendered.sort_by_key(|page| page.page_index);
        Ok(rendered)
    }

    fn render_run(
        &self,
        source: &Path,
        dir: &Path,
        run: &[usize],
        dpi: u32,
        sequence: usize,
        run_start: usize,
    ) -> Result<Vec<PathBuf>> {
        let first = run[0] + 1;
        let last = run[run.len() - 1] + 1;
        let prefix = format!("run-{sequence}-{run_start}-{first}-{last}-");
        let output_pattern = dir.join(format!("{prefix}%04d.png"));
        let stderr_path = dir.join(format!("stderr-{sequence}-{run_start}-{first}-{last}.log"));
        let stderr_file = std::fs::File::create(&stderr_path)
            .with_context(|| format!("create Ghostscript stderr log ({})", stderr_path.display()))?;
        let mut command = Command::new(self.binary());
        command
            .args([
                "-q",
                "-dSAFER",
                "-dBATCH",
                "-dNOPAUSE",
                "-sDEVICE=png16m",
                "-dUseCropBox",
                "-dTextAlphaBits=4",
                "-dGraphicsAlphaBits=4",
            ])
            .arg(format!("-r{dpi}"))
            .arg(format!("-dFirstPage={first}"))
            .arg(format!("-dLastPage={last}"))
            .arg(format!("-sOutputFile={}", output_pattern.display()))
            .arg(source)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));
        let mut child = command.spawn().map_err(|error| self.spawn_error(error))?;
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let stderr = read_stderr(&stderr_path);
                        bail!(
                            "Ghostscript timed out after {}s rendering PDF pages {first}-{last} at {dpi} DPI{}",
                            self.timeout.as_secs(),
                            format_stderr(&stderr)
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(anyhow!("Could not wait for Ghostscript: {error}"));
                }
            }
        };
        let stderr = read_stderr(&stderr_path);
        let mut outputs: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("list rendered pages in {}", dir.display()))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".png"))
            })
            .collect();
        outputs.sort();
        if !status.success() || outputs.len() != run.len() {
            bail!(
                "Ghostscript failed to render PDF pages {first}-{last} at {dpi} DPI ({}): rendered {} of {} page(s){}; repair or export the PDF and try again",
                status,
                outputs.len(),
                run.len(),
                format_stderr(&stderr)
            );
        }
        Ok(outputs)
    }
}

fn validate_render_request(pdf: &[u8], dpi: u32) -> Result<()> {
    if pdf.is_empty() {
        bail!("Cannot render an empty PDF payload");
    }
    if dpi == 0 || dpi > MAX_RENDER_DPI {
        bail!(
            "PDF render DPI {dpi} is outside the supported range 1..={MAX_RENDER_DPI}"
        );
    }
    Ok(())
}

fn normalized_page_indices(page_indices: &[usize]) -> Vec<usize> {
    let mut requested = page_indices.to_vec();
    requested.sort_unstable();
    requested.dedup();
    requested
}

/// A streaming page-rendering session for one PDF document.
///
/// The source PDF is written to a private temporary directory once so batches
/// do not rewrite it; [`Self::render_batch`] renders a bounded batch (at most
/// [`MAX_RENDER_BATCH_PAGES`] pages, callers normally pass
/// [`RENDER_BATCH_PAGES`]) and returns owned page rasters. Callers process and
/// drop each batch before rendering the next one, so only one batch of
/// full-page PNGs is resident at a time. The cumulative [`RenderBudget`] caps
/// pages and PNG bytes across every batch of the document.
///
/// All methods here are blocking (they spawn Ghostscript and wait for it with
/// bounded polling); async callers must run them under `spawn_blocking`.
pub struct PdfRenderSession {
    renderer: PdfRenderer,
    dir: tempfile::TempDir,
    source: PathBuf,
    dpi: u32,
    budget: RenderBudget,
    batch_sequence: usize,
}

impl PdfRenderSession {
    /// Prepare a render session, writing the source PDF once. Validates the
    /// payload, DPI and Ghostscript availability up front.
    pub fn new(renderer: &PdfRenderer, pdf: &[u8], dpi: u32) -> Result<Self> {
        validate_render_request(pdf, dpi)?;
        renderer.check()?;
        let dir = tempfile::tempdir()
            .context("create temporary directory for PDF page rendering")?;
        let source = dir.path().join("source.pdf");
        std::fs::write(&source, pdf)
            .with_context(|| format!("write temporary PDF for rendering ({})", source.display()))?;
        Ok(Self {
            renderer: renderer.clone(),
            dir,
            source,
            dpi,
            budget: RenderBudget::from_env(renderer.max_pages),
            batch_sequence: 0,
        })
    }

    /// Override the cumulative budget (defaults to the renderer's page limit
    /// and `RAYRAG_PDF_RENDER_BUDGET_BYTES`).
    pub fn with_budget(mut self, budget: RenderBudget) -> Self {
        self.budget = budget;
        self
    }

    /// Budget accounting so far (pages and bytes rendered for this document).
    pub fn budget(&self) -> RenderBudget {
        self.budget
    }

    /// Render one bounded batch of 0-based pages at the session DPI.
    ///
    /// Contiguous page runs in the batch share one Ghostscript invocation. The
    /// returned rasters are owned by the caller; dropping them releases PNG
    /// memory before the next batch is rendered.
    pub fn render_batch(&mut self, page_indices: &[usize]) -> Result<Vec<RenderedPage>> {
        let requested = normalized_page_indices(page_indices);
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        if requested.len() > MAX_RENDER_BATCH_PAGES {
            bail!(
                "Refusing to render {} PDF pages in one streaming batch (limit {}); split the page range into smaller batches so page rasters are released between batches",
                requested.len(),
                MAX_RENDER_BATCH_PAGES
            );
        }
        if requested.len() > self.budget.remaining_pages() {
            self.budget.charge(requested.len(), 0)?;
        }
        self.batch_sequence += 1;
        let sequence = self.batch_sequence;
        self.renderer.render_pages_in_dir(
            &self.source,
            self.dir.path(),
            &requested,
            self.dpi,
            &mut self.budget,
            sequence,
        )
    }

    /// Render one 0-based page in its own batch.
    pub fn render_page(&mut self, page_index: usize) -> Result<RenderedPage> {
        let mut pages = self.render_batch(&[page_index])?;
        pages.pop().ok_or_else(|| {
            anyhow!(
                "Ghostscript did not produce an image for PDF page {} at {} DPI",
                page_index + 1,
                self.dpi
            )
        })
    }
}

/// Number of pages in a loadable PDF.
pub fn page_count(pdf: &[u8]) -> Result<usize> {
    let document = super::pdf_stream::load_document(pdf)?;
    Ok(document.get_pages().len())
}

/// Crop a region out of a rendered page PNG. The box is in 72-DPI page points
/// (`top` measured down from the page's top edge), scaled by `zoom`
/// (`dpi / 72`), clamped to the page and truncated like upstream PIL `int()`
/// crops. Completely off-page/empty regions fail explicitly.
pub fn crop_png(png: &[u8], bbox: &BBox, zoom: f64) -> Result<Vec<u8>> {
    if !bbox.is_finite() || !zoom.is_finite() || zoom <= 0.0 {
        bail!(
            "Invalid PDF crop geometry (x0={}, x1={}, top={}, bottom={}, zoom={zoom})",
            bbox.x0,
            bbox.x1,
            bbox.top,
            bbox.bottom
        );
    }
    let decoded = decode_png_limited(png)?;
    let width = decoded.width();
    let height = decoded.height();
    let left = (bbox.x0 * zoom).clamp(0.0, f64::from(width)).trunc() as u32;
    let right = (bbox.x1 * zoom).clamp(0.0, f64::from(width)).trunc() as u32;
    let top = (bbox.top * zoom).clamp(0.0, f64::from(height)).trunc() as u32;
    let bottom = (bbox.bottom * zoom).clamp(0.0, f64::from(height)).trunc() as u32;
    if right <= left || bottom <= top {
        bail!(
            "PDF crop box (x={:.1}..{:.1}, top={:.1}..{:.1}) does not overlap the rendered page ({width}x{height} px at zoom {zoom})",
            bbox.x0,
            bbox.x1,
            bbox.top,
            bbox.bottom
        );
    }
    let cropped = decoded.crop_imm(left, top, right - left, bottom - top);
    let mut out = std::io::Cursor::new(Vec::new());
    cropped
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|error| anyhow!("Cannot encode PDF figure crop as PNG: {error}"))?;
    Ok(out.into_inner())
}

/// Paint glyph rectangles (PDF points, top-left origin, scaled by `zoom`)
/// white on a rendered page PNG, mirroring pdfplumber's glyph clipping: the
/// text layer is removed from the raster before an OCR pass so the same glyphs
/// are not read twice. Regions are rounded outward (`floor`/`ceil`) to cover
/// antialiased edges and clamped to the image; off-page regions are ignored.
/// Returns the input bytes unchanged when no region overlaps the image.
pub fn clip_png_glyphs(png: &[u8], glyphs: &[BBox], zoom: f64) -> Result<Vec<u8>> {
    if !zoom.is_finite() || zoom <= 0.0 {
        bail!("Invalid PDF glyph clip zoom {zoom}");
    }
    if glyphs.is_empty() {
        return Ok(png.to_vec());
    }
    let mut rgb = decode_png_limited(png)?.to_rgb8();
    let width = rgb.width();
    let height = rgb.height();
    let mut changed = false;
    for glyph in glyphs {
        anyhow::ensure!(
            glyph.is_finite(),
            "Invalid PDF glyph clip box (x0={}, x1={}, top={}, bottom={})",
            glyph.x0,
            glyph.x1,
            glyph.top,
            glyph.bottom
        );
        let left = (glyph.x0 * zoom).floor().clamp(0.0, f64::from(width)) as u32;
        let right = (glyph.x1 * zoom).ceil().clamp(0.0, f64::from(width)) as u32;
        let top = (glyph.top * zoom).floor().clamp(0.0, f64::from(height)) as u32;
        let bottom = (glyph.bottom * zoom).ceil().clamp(0.0, f64::from(height)) as u32;
        if right <= left || bottom <= top {
            continue;
        }
        changed = true;
        for y in top..bottom {
            let row = (u64::from(y) * u64::from(width) * 3) as usize;
            let start = row + left as usize * 3;
            let end = row + right as usize * 3;
            rgb.as_mut()[start..end].fill(255);
        }
    }
    if !changed {
        return Ok(png.to_vec());
    }
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(rgb)
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|error| anyhow!("Cannot encode clipped PDF page image as PNG: {error}"))?;
    Ok(out.into_inner())
}

fn decode_png_limited(png: &[u8]) -> Result<image::DynamicImage> {
    let mut reader = image::ImageReader::with_format(
        std::io::Cursor::new(png),
        image::ImageFormat::Png,
    );
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|error| anyhow!("Cannot decode rendered PDF page image: {error}"))
}

fn read_limited_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("inspect rendered PDF page image {}", path.display()))?;
    if metadata.len() > limit {
        bail!(
            "Rendered PDF page image is {} bytes, above the {} MiB safety limit; lower the render DPI or repair the PDF page box",
            metadata.len(),
            limit >> 20
        );
    }
    std::fs::read(path).with_context(|| format!("read rendered PDF page image {}", path.display()))
}

fn read_stderr(path: &Path) -> String {
    let mut bytes = std::fs::read(path).unwrap_or_default();
    if bytes.len() as u64 > MAX_STDERR_BYTES {
        bytes.truncate(MAX_STDERR_BYTES as usize);
    }
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn format_stderr(stderr: &str) -> String {
    if stderr.is_empty() {
        String::new()
    } else {
        format!(": {stderr}")
    }
}

fn png_dimensions(png: &[u8]) -> Result<(u32, u32)> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
        bail!("Ghostscript output is not a valid PNG image");
    }
    let width = u32::from_be_bytes(png[16..20].try_into().expect("4-byte width"));
    let height = u32::from_be_bytes(png[20..24].try_into().expect("4-byte height"));
    Ok((width, height))
}


