//! Runtime tracing target-level configuration compatible with RAGFlow's log API.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};
use tracing_subscriber::filter::{LevelFilter, Targets};

const ROOT_TARGET: &str = "root";

type ReloadFn = dyn Fn(Targets) -> Result<(), String> + Send + Sync;

#[derive(Clone)]
pub struct LogLevelManager {
    levels: Arc<RwLock<BTreeMap<String, String>>>,
    reload: Option<Arc<ReloadFn>>,
}

impl LogLevelManager {
    pub fn from_env() -> Self {
        let mut levels = BTreeMap::from([
            ("pdfminer".to_owned(), "WARNING".to_owned()),
            ("peewee".to_owned(), "WARNING".to_owned()),
            (ROOT_TARGET.to_owned(), "INFO".to_owned()),
        ]);
        // Rust operators naturally reach for RUST_LOG. It is the fallback when the
        // RAGFlow-style LOG_LEVELS map is absent; LOG_LEVELS still wins on conflicts.
        if let Ok(config) = std::env::var("RUST_LOG") {
            for (target, level) in rust_log_levels(&config) {
                levels.insert(target, level);
            }
        }
        if let Ok(config) = std::env::var("LOG_LEVELS") {
            for (target, level) in log_levels_from_config(&config) {
                levels.insert(target, level);
            }
        }
        Self {
            levels: Arc::new(RwLock::new(levels)),
            reload: None,
        }
    }

    pub fn in_memory() -> Self {
        Self::from_levels(BTreeMap::from([(
            ROOT_TARGET.to_owned(),
            "INFO".to_owned(),
        )]))
    }

    fn from_levels(levels: BTreeMap<String, String>) -> Self {
        Self {
            levels: Arc::new(RwLock::new(levels)),
            reload: None,
        }
    }

    fn with_reload(
        mut self,
        reload: impl Fn(Targets) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.reload = Some(Arc::new(reload));
        self
    }

    pub fn levels(&self) -> BTreeMap<String, String> {
        self.levels.read().unwrap().clone()
    }

    pub fn set_level(&self, target: &str, level: &str) -> Result<String, SetLogLevelError> {
        let canonical = canonical_level(level).ok_or(SetLogLevelError::InvalidLevel)?;
        let mut next = self.levels();
        next.insert(target.to_owned(), canonical.to_owned());
        if let Some(reload) = &self.reload {
            reload(targets_for(&next)).map_err(SetLogLevelError::Reload)?;
        }
        *self.levels.write().unwrap() = next;
        Ok(canonical.to_owned())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SetLogLevelError {
    #[error("invalid log level")]
    InvalidLevel,
    #[error("failed to reload tracing filter: {0}")]
    Reload(String),
}

fn canonical_level(level: &str) -> Option<&'static str> {
    match level.trim().to_ascii_uppercase().as_str() {
        "CRITICAL" | "FATAL" => Some("CRITICAL"),
        "ERROR" => Some("ERROR"),
        "WARNING" | "WARN" => Some("WARNING"),
        "INFO" => Some("INFO"),
        "DEBUG" => Some("DEBUG"),
        "NOTSET" => Some("NOTSET"),
        _ => None,
    }
}

/// Translate a Rust-ecosystem `RUST_LOG` value into the RAGFlow-style level map.
/// A bare directive (`debug`) sets the root level; `target=level` entries set
/// per-target levels. `trace` maps to DEBUG (the manager has no TRACE level) and
/// `off` to CRITICAL (errors only).
fn rust_log_levels(config: &str) -> BTreeMap<String, String> {
    let mut levels = BTreeMap::new();
    for directive in config.split(',') {
        let directive = directive.trim();
        if directive.is_empty() {
            continue;
        }
        match directive.split_once('=') {
            Some((target, level)) => {
                let target = target.trim();
                if target.is_empty() {
                    continue;
                }
                if let Some(level) = rust_log_level(level) {
                    levels.insert(target.to_owned(), level.to_owned());
                }
            }
            None => {
                if let Some(level) = rust_log_level(directive) {
                    levels.insert(ROOT_TARGET.to_owned(), level.to_owned());
                }
            }
        }
    }
    levels
}

/// Parse the RAGFlow-style `LOG_LEVELS` map. A bare directive (`info`) sets the
/// root level, matching the template's documented `info,ragflow=debug,h2=warn`
/// example; `target=level` entries override that target.
fn log_levels_from_config(config: &str) -> BTreeMap<String, String> {
    let mut levels = BTreeMap::new();
    for assignment in config.split(',') {
        let assignment = assignment.trim();
        if assignment.is_empty() {
            continue;
        }
        match assignment.split_once('=') {
            Some((target, level)) => {
                let target = target.trim();
                if target.is_empty() {
                    continue;
                }
                let canonical = canonical_level(level).unwrap_or("INFO");
                levels.insert(target.to_owned(), canonical.to_owned());
            }
            None => {
                if let Some(level) = canonical_level(assignment) {
                    levels.insert(ROOT_TARGET.to_owned(), level.to_owned());
                }
            }
        }
    }
    levels
}

fn rust_log_level(level: &str) -> Option<&'static str> {
    match level.trim().to_ascii_lowercase().as_str() {
        "trace" | "debug" => Some("DEBUG"),
        "info" => Some("INFO"),
        "warn" | "warning" => Some("WARNING"),
        "error" => Some("ERROR"),
        "off" => Some("CRITICAL"),
        _ => canonical_level(level),
    }
}

fn filter_level(level: &str) -> LevelFilter {
    match level {
        "CRITICAL" | "ERROR" => LevelFilter::ERROR,
        "WARNING" => LevelFilter::WARN,
        "INFO" => LevelFilter::INFO,
        "DEBUG" | "NOTSET" => LevelFilter::DEBUG,
        _ => LevelFilter::INFO,
    }
}

fn targets_for(levels: &BTreeMap<String, String>) -> Targets {
    let mut targets = Targets::new().with_default(filter_level(
        levels
            .get(ROOT_TARGET)
            .map(String::as_str)
            .unwrap_or("INFO"),
    ));
    for (target, level) in levels {
        if target != ROOT_TARGET && level != "NOTSET" {
            targets = targets.with_target(target.clone(), filter_level(level));
        }
    }
    targets
}

pub fn init() -> LogLevelManager {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    let manager = LogLevelManager::from_env();
    let (filter, handle) = tracing_subscriber::reload::Layer::new(targets_for(&manager.levels()));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .init();
    manager.with_reload(move |targets| handle.reload(targets).map_err(|error| error.to_string()))
}


