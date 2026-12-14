//! Video frame sampling for the picture parser.
//!
//! Mirrors upstream `rag/app/picture.py`'s video path plus CV
//! `_describe_video_frame`: three representative frames (10% / 50% / 90% of the
//! duration) are described by the vision model in one request. Frame extraction
//! shells out to `ffmpeg`/`ffprobe`; when they are missing the error names the
//! dependency and how to install it.

use crate::Result;
use std::path::Path;
use std::process::Command;

/// Upstream `_resolve_video_prompt` fallback.
pub const DEFAULT_VIDEO_PROMPT: &str = "Please summarize this video in proper sentences.";

/// Extensions handled by the video branch (mirrors `rag/app/picture.py VIDEO_EXTS`).
pub const VIDEO_EXTS: [&str; 11] = [
    ".mp4", ".mov", ".avi", ".flv", ".mpeg", ".mpg", ".webm", ".wmv", ".3gp", ".3gpp", ".mkv",
];

const FRAME_RATIOS: [f64; 3] = [0.1, 0.5, 0.9];
const MAX_FRAME_WIDTH: u32 = 1280;

/// True when the file name carries one of the upstream video extensions.
pub fn is_video_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIDEO_EXTS
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// Extract up to three JPEG frames at 10/50/90% of the video duration.
pub fn extract_video_frames(data: &[u8], filename: &str) -> Result<Vec<Vec<u8>>> {
    let extension = Path::new(filename)
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("mp4");
    let dir = std::env::temp_dir().join(format!("rayrag-video-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    let source = dir.join(format!("source.{extension}"));
    let result = (|| -> Result<Vec<Vec<u8>>> {
        std::fs::write(&source, data)?;
        let duration = video_duration_seconds(&source)?;
        let mut frames = Vec::new();
        for ratio in FRAME_RATIOS {
            if let Some(frame) = extract_frame(&source, (duration * ratio).max(0.0))? {
                frames.push(frame);
            }
        }
        if frames.is_empty()
            && let Some(frame) = extract_frame(&source, 0.0)?
        {
            frames.push(frame);
        }
        if frames.is_empty() {
            anyhow::bail!(
                "No frame could be extracted from {filename}. Check that the file is a valid video (ffmpeg could not decode it) and convert it to MP4/H.264, then upload it again."
            );
        }
        Ok(frames)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn video_duration_seconds(path: &Path) -> Result<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .map_err(|error| missing_tool_error("ffprobe", error))?;
    if !output.status.success() {
        anyhow::bail!(
            "ffprobe could not read the video duration: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let duration = text.trim().parse::<f64>().unwrap_or(0.0);
    Ok(if duration.is_finite() && duration > 0.0 {
        duration
    } else {
        0.0
    })
}

fn extract_frame(path: &Path, timestamp: f64) -> Result<Option<Vec<u8>>> {
    let scale = format!("scale='min({MAX_FRAME_WIDTH},iw)':-2");
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &format!("{timestamp:.3}"), "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &scale,
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-",
        ])
        .output()
        .map_err(|error| missing_tool_error("ffmpeg", error))?;
    if !output.status.success() || output.stdout.is_empty() {
        return Ok(None);
    }
    Ok(Some(output.stdout))
}

fn missing_tool_error(tool: &str, error: std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        anyhow::anyhow!(
            "Video parsing requires `{tool}` on PATH. Install ffmpeg (the Docker image ships it; on a host or FPK run `apt-get install ffmpeg` or equivalent), then parse the video again."
        )
    } else {
        anyhow::anyhow!("Could not run {tool} for video frame extraction: {error}")
    }
}


