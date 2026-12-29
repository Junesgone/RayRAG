//! WhatsApp gateway process manager (RAGFlow
//! `api/channels/whatsapp/gateway.py`).
//!
//! The Node gateway (`gateway-node/index.js`) is not bundled in this repository,
//! so the gateway command comes from `WHATSAPP_GATEWAY_COMMAND` (empty command
//! => a single warning and no process, matching upstream's "command is not
//! configured" path). `sync_whatsapp_gateway(enabled)` starts the child process
//! when any WhatsApp channel is active and stops it otherwise; the wire
//! protocol is plain HTTP + WebSocket served by the external gateway.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{info, warn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhatsAppGatewayConfig {
    pub command: Vec<String>,
    pub cwd: String,
    pub enabled: bool,
}

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

/// Split a command line into argv, honouring single/double quotes and
/// backslash escapes (same intent as Python `shlex.split`).
pub fn parse_command(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    let mut has_token = false;
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else if ch == '\\' && active == '"' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        has_token = true;
                    }
                }
                c if c.is_whitespace() => {
                    if has_token || !current.is_empty() {
                        args.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                c => {
                    current.push(c);
                    has_token = true;
                }
            },
        }
    }
    if has_token || !current.is_empty() {
        args.push(current);
    }
    args
}

/// Resolve the gateway configuration from the environment
/// (`WHATSAPP_GATEWAY_COMMAND`, `WHATSAPP_GATEWAY_WORKDIR`,
/// `WHATSAPP_GATEWAY_ENABLED`).
pub fn gateway_config_from_env() -> WhatsAppGatewayConfig {
    let command = std::env::var("WHATSAPP_GATEWAY_COMMAND")
        .ok()
        .map(|raw| parse_command(&raw))
        .unwrap_or_default();
    let cwd = std::env::var("WHATSAPP_GATEWAY_WORKDIR")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("src/channels/whatsapp-gateway");
            entry.to_string_lossy().to_string()
        });
    WhatsAppGatewayConfig {
        command,
        cwd,
        enabled: env_flag("WHATSAPP_GATEWAY_ENABLED", true),
    }
}

struct GatewayRuntime {
    child: Option<Child>,
    warned_missing_command: bool,
}

static RUNTIME: OnceLock<Mutex<GatewayRuntime>> = OnceLock::new();

/// Monotonic token of the latest sync/stop request. A request that observes a
/// newer generation must not mutate gateway state.
static SYNC_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Maximum time to wait for the gateway to exit after SIGTERM before sending
/// SIGKILL.
const GATEWAY_STOP_GRACE: Duration = Duration::from_secs(10);

fn runtime() -> &'static Mutex<GatewayRuntime> {
    RUNTIME.get_or_init(|| {
        Mutex::new(GatewayRuntime {
            child: None,
            warned_missing_command: false,
        })
    })
}

async fn child_running(child: &mut Option<Child>) -> bool {
    let Some(process) = child.as_mut() else {
        return false;
    };
    match process.try_wait() {
        Ok(None) => true,
        Ok(Some(status)) => {
            info!("WhatsApp gateway exited with status {status}");
            *child = None;
            false
        }
        Err(error) => {
            warn!("WhatsApp gateway wait failed: {error}");
            *child = None;
            false
        }
    }
}

fn next_generation(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
}

fn is_current_generation(counter: &AtomicU64, token: u64) -> bool {
    counter.load(Ordering::SeqCst) == token
}

async fn take_running_child(runtime: &mut GatewayRuntime) -> Option<Child> {
    if child_running(&mut runtime.child).await {
        runtime.child.take()
    } else {
        None
    }
}

/// Stop a detached gateway child: on Unix send SIGTERM, wait up to `grace`
/// for the process to exit, then fall back to SIGKILL. Callers must drop the
/// runtime lock before awaiting this so a slow exit does not block new syncs.
async fn stop_child(mut child: Child, grace: Duration) {
    info!("stopping WhatsApp gateway");
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            if result != 0 {
                let error = std::io::Error::last_os_error();
                warn!("failed to send SIGTERM to WhatsApp gateway (pid {pid}): {error}");
            }
        }
        match tokio::time::timeout(grace, child.wait()).await {
            Ok(Ok(status)) => {
                info!("WhatsApp gateway stopped after SIGTERM ({status})");
                return;
            }
            Ok(Err(error)) => {
                warn!("WhatsApp gateway wait error: {error}");
                return;
            }
            Err(_) => {
                warn!("WhatsApp gateway did not stop within {grace:?}; sending SIGKILL");
                match child.kill().await {
                    Ok(()) => info!("WhatsApp gateway killed"),
                    Err(error) => warn!("WhatsApp gateway kill error: {error}"),
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.start_kill();
        match tokio::time::timeout(grace, child.wait()).await {
            Ok(Ok(status)) => info!("WhatsApp gateway stopped ({status})"),
            Ok(Err(error)) => warn!("WhatsApp gateway wait error: {error}"),
            Err(_) => {
                let _ = child.kill().await;
                warn!("WhatsApp gateway did not stop in time; killed");
            }
        }
    }
}

async fn sync_gateway_with_token(
    state: &Mutex<GatewayRuntime>,
    generation: &AtomicU64,
    token: u64,
    enabled: bool,
    config: &WhatsAppGatewayConfig,
    grace: Duration,
) -> anyhow::Result<()> {
    let should_run = enabled && config.enabled && !config.command.is_empty();
    if !should_run {
        let child = {
            let mut guard = state.lock().await;
            if !is_current_generation(generation, token) {
                return Ok(());
            }
            let child = take_running_child(&mut guard).await;
            if enabled && config.command.is_empty() && !guard.warned_missing_command {
                warn!("WhatsApp gateway command is not configured; gateway will not start");
                guard.warned_missing_command = true;
            }
            child
        };
        if let Some(child) = child {
            stop_child(child, grace).await;
        }
        return Ok(());
    }
    let mut guard = state.lock().await;
    if !is_current_generation(generation, token) {
        return Ok(());
    }
    guard.warned_missing_command = false;
    if child_running(&mut guard.child).await {
        return Ok(());
    }
    info!("starting WhatsApp gateway: {}", config.command.join(" "));
    let mut command = Command::new(&config.command[0]);
    command.args(&config.command[1..]);
    if !config.cwd.trim().is_empty() {
        command.current_dir(&config.cwd);
    }
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    match command.spawn() {
        Ok(child) => {
            guard.child = Some(child);
            Ok(())
        }
        Err(error) => {
            warn!(
                "failed to start WhatsApp gateway '{}': {error}",
                config.command[0]
            );
            Err(anyhow::anyhow!(
                "failed to start WhatsApp gateway '{}': {error}",
                config.command[0]
            ))
        }
    }
}

async fn stop_gateway_with_token(
    state: &Mutex<GatewayRuntime>,
    generation: &AtomicU64,
    token: u64,
    grace: Duration,
) {
    let child = {
        let mut guard = state.lock().await;
        if !is_current_generation(generation, token) {
            return;
        }
        take_running_child(&mut guard).await
    };
    if let Some(child) = child {
        stop_child(child, grace).await;
    }
}

/// Sync the gateway process with the given configuration: start it when
/// `enabled` and the config allows it, stop it otherwise. Each call mints a
/// new generation token so a concurrent older sync that has not mutated state
/// yet (or is still waiting for a graceful stop) cannot override this call.
pub async fn sync_whatsapp_gateway_with_config(
    enabled: bool,
    config: &WhatsAppGatewayConfig,
) -> anyhow::Result<()> {
    let token = next_generation(&SYNC_GENERATION);
    sync_gateway_with_token(
        runtime(),
        &SYNC_GENERATION,
        token,
        enabled,
        config,
        GATEWAY_STOP_GRACE,
    )
    .await
}

/// Entry point used by the server bootstrap: resolve env config and sync.
pub async fn sync_whatsapp_gateway(enabled: bool) -> anyhow::Result<()> {
    let config = gateway_config_from_env();
    sync_whatsapp_gateway_with_config(enabled, &config).await
}

/// Whether the managed gateway child process is currently alive.
pub async fn whatsapp_gateway_running() -> bool {
    let mut guard = runtime().lock().await;
    child_running(&mut guard.child).await
}

/// Stop the managed gateway child process, if any.
pub async fn stop_whatsapp_gateway() {
    let token = next_generation(&SYNC_GENERATION);
    stop_gateway_with_token(runtime(), &SYNC_GENERATION, token, GATEWAY_STOP_GRACE).await;
}


