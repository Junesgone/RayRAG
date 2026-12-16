//! Host resource detection and the runtime parameters derived from it.
//!
//! The deployment sizes itself from the machine it actually runs on instead of
//! shipping a fixed guess: an NAS with four cores and 8 GB must not ingest four
//! documents at once, and a 128 GB workstation with sixteen cores can afford more
//! than the conservative default. Everything stays overridable — an explicit
//! `RAYRAG_MAX_CONCURRENT_TASKS` (or any other documented knob) always wins, so the
//! automatic value is a starting point, not a policy.
//!
//! Only `/proc/meminfo` is read (Linux); anywhere else the memory figure is simply
//! unknown and the CPU count alone decides.

use std::path::Path;

/// Bytes this process assumes one in-flight document costs while it is parsed,
/// chunked and embedded (file bytes plus parsed text plus vectors plus parser
/// scratch space). Deliberately a worst-case figure for a large document: sizing the
/// batch from a small document would be exactly the mistake that lets ingestion eat
/// the machine.
pub const BYTES_PER_DOCUMENT_TASK: u64 = 512 << 20;

/// Upper bound for the derived worker count: parallelism past this point buys
/// little and multiplies the memory a single batch can hold.
pub const MAX_DOCUMENT_TASKS: usize = 8;

/// What the host looks like right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostResources {
    /// Logical CPUs (`available_parallelism`), at least 1.
    pub cpus: usize,
    /// `MemAvailable` from `/proc/meminfo`, when the host exposes it.
    pub available_memory_bytes: Option<u64>,
}

impl HostResources {
    /// Detect the current host.
    pub fn detect() -> Self {
        Self {
            cpus: std::thread::available_parallelism()
                .map(|value| value.get())
                .unwrap_or(1),
            available_memory_bytes: available_memory_with_cgroup(read_mem_available(Path::new(
                "/proc/meminfo",
            ))),
        }
    }

    /// How many documents may be parsed concurrently.
    ///
    /// Half the CPUs (the other half stays available for HTTP and search) limited by
    /// how many `BYTES_PER_DOCUMENT_TASK` slices the *available* memory can hold,
    /// and never more than [`MAX_DOCUMENT_TASKS`]. Memory is judged against 3/4 of
    /// what is free so the process cannot eat the whole machine on its own.
    pub fn document_task_limit(&self) -> usize {
        let by_cpu = (self.cpus / 2).max(1);
        let by_memory = match self.available_memory_bytes {
            Some(bytes) => {
                let budget = bytes / 4 * 3;
                ((budget / BYTES_PER_DOCUMENT_TASK).max(1)) as usize
            }
            None => MAX_DOCUMENT_TASKS,
        };
        by_cpu.min(by_memory).clamp(1, MAX_DOCUMENT_TASKS)
    }

    /// One-line summary for the startup log and `/api/v1/system/status`.
    pub fn summary(&self) -> String {
        match self.available_memory_bytes {
            Some(bytes) => format!(
                "{} cpus, {:.1} GiB available",
                self.cpus,
                bytes as f64 / (1024.0 * 1024.0 * 1024.0)
            ),
            None => format!("{} cpus, available memory unknown", self.cpus),
        }
    }
}

/// Parse `MemAvailable` (kB) out of `/proc/meminfo`-style content.
pub fn parse_mem_available(content: &str) -> Option<u64> {
    for line in content.lines() {
        let Some(rest) = line.strip_prefix("MemAvailable:") else {
            continue;
        };
        let value = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())?;
        // `/proc/meminfo` reports kB.
        return Some(value.saturating_mul(1024));
    }
    None
}

fn read_mem_available(path: &Path) -> Option<u64> {
    let content = std::fs::read_to_string(path).ok()?;
    parse_mem_available(&content)
}

/// Parse a cgroup memory limit file body.
///
/// cgroup v2 writes `memory.max` (bytes, or the literal `max` when unlimited) and
/// cgroup v1 writes `memory.limit_in_bytes` (bytes, or a sentinel close to
/// `u64::MAX`). Both "no limit" spellings parse to `None`.
pub fn parse_cgroup_memory_limit(content: &str) -> Option<u64> {
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("max") {
        return None;
    }
    let value = trimmed.parse::<u64>().ok()?;
    // cgroup v1 reports "unlimited" as a huge sentinel; anything at or above
    // 1 EiB is not a real limit.
    if value >= (1_u64 << 60) {
        return None;
    }
    Some(value)
}

/// Parse a cgroup memory usage file body (`memory.current` / `memory.usage_in_bytes`).
pub fn parse_cgroup_memory_usage(content: &str) -> Option<u64> {
    content.trim().parse::<u64>().ok()
}

fn read_first_existing(paths: &[&str]) -> Option<String> {
    paths
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
}

/// The container's memory ceiling, when this process runs inside a cgroup.
///
/// `/proc/meminfo` reports the *host*, so a 6 GiB container on a 128 GiB NAS looks
/// like it may use 128 GiB. The cgroup limit is the number that actually decides
/// whether the process is killed.
fn read_cgroup_memory_limit() -> Option<u64> {
    let content = read_first_existing(&[
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ])?;
    parse_cgroup_memory_limit(&content)
}

fn read_cgroup_memory_usage() -> Option<u64> {
    let content = read_first_existing(&[
        "/sys/fs/cgroup/memory.current",
        "/sys/fs/cgroup/memory/memory.usage_in_bytes",
    ])?;
    parse_cgroup_memory_usage(&content)
}

/// Available memory for this process: the smaller of the host figure and what is
/// left under the cgroup ceiling.
fn available_memory_with_cgroup(host: Option<u64>) -> Option<u64> {
    let Some(limit) = read_cgroup_memory_limit() else {
        return host;
    };
    let headroom = limit.saturating_sub(read_cgroup_memory_usage().unwrap_or(0));
    Some(match host {
        Some(bytes) => bytes.min(headroom),
        None => headroom,
    })
}

/// One GPU as reported by `nvidia-smi`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuInfo {
    pub name: String,
    /// `memory.total` in bytes, when `nvidia-smi` reported it.
    pub memory_bytes: Option<u64>,
}

/// Parse `nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits`
/// output. Lines without a name are ignored; the memory column accepts the
/// plain MiB figure (nounits) and a trailing `MiB`.
pub fn parse_nvidia_smi_csv(content: &str) -> Vec<GpuInfo> {
    let mut gpus = Vec::new();
    for line in content.lines() {
        let mut columns = line.split(',').map(str::trim);
        let Some(name) = columns.next().filter(|name| !name.is_empty()) else {
            continue;
        };
        let memory_bytes = columns
            .next()
            .map(|value| value.strip_suffix("MiB").unwrap_or(value))
            .map(str::trim)
            .and_then(|value| value.parse::<u64>().ok())
            .map(|mib| mib.saturating_mul(1024 * 1024));
        gpus.push(GpuInfo {
            name: name.to_string(),
            memory_bytes,
        });
    }
    gpus
}

/// Optional hardware probes must never hold up server startup. On hosts where
/// the GPU driver is busy (for example while an LLM owns the card),
/// `nvidia-smi` can block in an uninterruptible state; wait at most this long
/// (or `RAYRAG_CMD_TIMEOUT` when the operator configured something shorter).
const GPU_PROBE_TIMEOUT_SECS: u64 = 5;

/// Run a short probe command with a hard timeout, collecting stdout.
///
/// The child's stdin is closed and stderr is discarded so a blocked driver
/// cannot hold a terminal open. On timeout the child is killed and reaped on a
/// detached thread (a killed process stuck in the driver may not exit at once,
/// and the HTTP server must not wait for it).
fn run_bounded_stdout(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Option<(std::process::ExitStatus, Vec<u8>)> {
    use std::io::Read as _;
    use std::process::Stdio;
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = Vec::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_end(&mut stdout);
                }
                return Some((status, stdout));
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    tracing::warn!(
                        program,
                        timeout_ms = timeout.as_millis(),
                        "hardware probe command timed out; continuing without its result"
                    );
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return None;
            }
        }
    }
}

/// Detect NVIDIA GPUs via `nvidia-smi` (best effort: missing driver or binary
/// yields an empty list; a hung driver is bounded by the probe timeout).
pub fn detect_gpus() -> Vec<GpuInfo> {
    let timeout = std::time::Duration::from_secs(
        crate::common::cmd_timeout::seconds().min(GPU_PROBE_TIMEOUT_SECS),
    );
    let Some((status, stdout)) = run_bounded_stdout(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ],
        timeout,
    ) else {
        return Vec::new();
    };
    if status.success() {
        parse_nvidia_smi_csv(&String::from_utf8_lossy(&stdout))
    } else {
        Vec::new()
    }
}

/// One-line GPU summary for logs (`""` when no GPU is visible).
pub fn gpu_summary(gpus: &[GpuInfo]) -> String {
    if gpus.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = gpus
        .iter()
        .map(|gpu| match gpu.memory_bytes {
            Some(bytes) => format!("{} ({:.0} MiB)", gpu.name, bytes as f64 / (1024.0 * 1024.0)),
            None => gpu.name.clone(),
        })
        .collect();
    format!("{} × [{}]", gpus.len(), parts.join("; "))
}


