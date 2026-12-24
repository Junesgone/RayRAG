//! RAGFlow ingestion (data-pipeline) logs — `api/apps/restful_apis/dataset_api.py`
//! (`/datasets/<dataset_id>/ingestions`, `/ingestions/<log_id>`,
//! `/ingestions/summary`) and the `PipelineOperationLog` rows behind them.
//!
//! `pages/dataflow-result/index.tsx` reads a log through
//! `GET /datasets/{id}/ingestions/{log_id}` and rebuilds the whole page from the
//! returned `dsl`: `dsl.graph.nodes` becomes the timeline, `dsl.path` the
//! execution order and `components[key].obj.params.outputs` the right-hand
//! parser panel (`output_format` selects which output key is displayed).
//!
//! RayRAG's parsing is a fixed sequence rather than a canvas, so the DSL is
//! synthesized from the stages the run actually executed
//! (`crate::pipeline::PipelineReport`) with their measured elapsed time and
//! produced outputs. The wire contract, the field set and the error strings are
//! upstream's; the component bodies are RayRAG's own report.

use crate::pipeline::PipelineReport;
use crate::server::{AppState, AuthContext};
use anyhow::Context;
use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    response::{IntoResponse, Response},
};
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

/// One `PipelineOperationLog` row in the upstream field set
/// (`PipelineOperationLogService.get_file_logs_fields`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestionLog {
    pub id: String,
    pub tenant_id: String,
    pub kb_id: String,
    #[serde(default)]
    pub document_id: String,
    #[serde(default)]
    pub document_name: String,
    #[serde(default)]
    pub document_suffix: String,
    #[serde(default)]
    pub document_type: String,
    #[serde(default)]
    pub parser_id: String,
    #[serde(default)]
    pub pipeline_id: String,
    #[serde(default)]
    pub pipeline_title: String,
    #[serde(default)]
    pub source_from: String,
    /// Canvas snapshot the dataflow-result page renders.
    #[serde(default)]
    pub dsl: serde_json::Value,
    pub progress: f32,
    #[serde(default)]
    pub progress_msg: String,
    /// `unstart` | `running` | `done` | `failed` | `cancelled`.
    #[serde(default)]
    pub operation_status: String,
    #[serde(default)]
    pub status: String,
    #[serde(default = "default_task_type")]
    pub task_type: String,
    /// Upstream avatar column: the dataset/document thumbnail carried by the log row.
    #[serde(default)]
    pub avatar: String,
    #[serde(default = "default_log_type")]
    pub log_type: String,
    #[serde(default)]
    pub process_begin_at: u64,
    #[serde(default)]
    pub process_duration: f64,
    pub create_time: u64,
    #[serde(default)]
    pub create_date: String,
    pub update_time: u64,
    #[serde(default)]
    pub update_date: String,
}

fn default_task_type() -> String {
    "dataflow".into()
}

fn default_log_type() -> String {
    "file".into()
}

#[derive(Serialize)]
struct IngestionSnapshotRef<'a> {
    ingestion_logs: SnapshotLogs<'a>,
}

struct SnapshotLogs<'a>(&'a [LogEntry]);

impl Serialize for SnapshotLogs<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for entry in self.0 {
            sequence.serialize_element(&entry.log)?;
        }
        sequence.end()
    }
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0 += buffer.len();
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Compact JSON size of one log row, counted without allocating the JSON
/// buffer. Used to keep the global byte cap O(changed rows) per mutation.
fn serialized_log_size(log: &IngestionLog) -> anyhow::Result<usize> {
    let mut writer = CountingWriter(0);
    serde_json::to_writer(&mut writer, log)?;
    Ok(writer.0)
}

struct LogEntry {
    log: IngestionLog,
    bytes: usize,
}

struct LogState {
    entries: Vec<LogEntry>,
    total_bytes: usize,
}

impl Default for LogState {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            total_bytes: 0,
        }
    }
}

/// Global ingestion-log caps across every dataset. Per-dataset retention stays
/// `PIPELINE_OPERATION_LOG_LIMIT` (default 1000); these caps keep the in-memory
/// table and its snapshot bounded when many datasets/retries accumulate logs.
const GLOBAL_INGESTION_LOG_LIMIT: usize = 10_000;
const GLOBAL_INGESTION_LOG_BYTES: usize = 64 * 1024 * 1024;

pub struct IngestionLogStore {
    state: RwLock<LogState>,
    path: Option<PathBuf>,
    save_lock: Mutex<()>,
    global_limit: usize,
    global_bytes: usize,
}

/// Parse RAGFlow's `PIPELINE_OPERATION_LOG_LIMIT` (default 1000 per dataset).
fn parse_pipeline_operation_log_limit(value: Option<&str>) -> anyhow::Result<Option<usize>> {
    match value.map(str::trim).filter(|text| !text.is_empty()) {
        None => Ok(None),
        Some(text) => text.parse::<usize>().map(Some).map_err(|error| {
            anyhow::anyhow!(
                "Invalid PIPELINE_OPERATION_LOG_LIMIT {text:?}: {error}. Expected a non-negative integer (default 1000)."
            )
        }),
    }
}

/// Effective per-dataset log cap; invalid values are reported and fall back to
/// the upstream default 1000.
fn pipeline_operation_log_limit() -> usize {
    let raw = std::env::var("PIPELINE_OPERATION_LOG_LIMIT").ok();
    match parse_pipeline_operation_log_limit(raw.as_deref()) {
        Ok(Some(limit)) => limit,
        Ok(None) => 1000,
        Err(error) => {
            tracing::error!("{error}; falling back to 1000");
            1000
        }
    }
}

impl IngestionLogStore {
    pub fn new(path: &str) -> anyhow::Result<Self> {
        Self::new_with_limits(
            path,
            GLOBAL_INGESTION_LOG_LIMIT,
            GLOBAL_INGESTION_LOG_BYTES,
        )
    }

    fn new_with_limits(
        path: &str,
        global_limit: usize,
        global_bytes: usize,
    ) -> anyhow::Result<Self> {
        let path = PathBuf::from(path);
        crate::persistence::restore_if_missing(&path)?;
        let existed = path.exists();
        let (state, trimmed) = if existed {
            load_state(&path, global_limit, global_bytes)?
        } else {
            (LogState::default(), false)
        };
        if trimmed {
            tracing::info!(
                path = %path.display(),
                global_limit,
                global_bytes,
                "Trimmed ingestion log snapshot to the global retention limits"
            );
        }
        let store = Self {
            state: RwLock::new(state),
            path: Some(path),
            save_lock: Mutex::new(()),
            global_limit,
            global_bytes,
        };
        // Rewrite only a newly created or trimmed snapshot; an ordinary startup
        // no longer clones and re-serializes the whole table.
        if !existed || trimmed {
            store.persist_snapshot()?;
        }
        Ok(store)
    }

    pub fn in_memory() -> Self {
        Self::in_memory_with_limits(GLOBAL_INGESTION_LOG_LIMIT, GLOBAL_INGESTION_LOG_BYTES)
    }

    fn in_memory_with_limits(global_limit: usize, global_bytes: usize) -> Self {
        Self {
            state: RwLock::new(LogState::default()),
            path: None,
            save_lock: Mutex::new(()),
            global_limit,
            global_bytes,
        }
    }

    /// Serialize the stored rows directly (no full-table clone) and atomically
    /// replace the snapshot. Callers hold `save_lock` so snapshots land in
    /// mutation order; the state lock is released before the disk write.
    fn persist_snapshot(&self) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let bytes = {
            let state = self.state.read().unwrap();
            snapshot_bytes(&state.entries)?
        };
        crate::persistence::atomic_write(path, &bytes)
    }

    pub fn insert(&self, log: IngestionLog) -> anyhow::Result<IngestionLog> {
        self.insert_with_caps(
            log,
            pipeline_operation_log_limit(),
            self.global_limit,
            self.global_bytes,
        )
    }

    fn insert_with_limit(&self, log: IngestionLog, limit: usize) -> anyhow::Result<IngestionLog> {
        self.insert_with_caps(log, limit, self.global_limit, self.global_bytes)
    }

    fn insert_with_caps(
        &self,
        log: IngestionLog,
        limit: usize,
        global_limit: usize,
        global_bytes: usize,
    ) -> anyhow::Result<IngestionLog> {
        let kb_id = log.kb_id.clone();
        let bytes = serialized_log_size(&log)?;
        // Lock order is always `save_lock` then `state`: mutations and their
        // snapshots stay in the same order (no stale snapshot can overwrite a
        // newer one) while the disk write happens outside the state lock.
        let _save_guard = self.save_lock.lock().unwrap();
        {
            let mut state = self.state.write().unwrap();
            state.total_bytes += bytes;
            state.entries.push(LogEntry {
                log: log.clone(),
                bytes,
            });
            // Upstream PipelineOperationLogService.create keeps only the latest
            // PIPELINE_OPERATION_LOG_LIMIT rows per kb_id (default 1000).
            prune_for_kb(&mut state, &kb_id, limit);
            enforce_global_limits(&mut state, global_limit, global_bytes);
        }
        self.persist_snapshot()?;
        Ok(log)
    }

    pub fn get(&self, kb_id: &str, log_id: &str) -> Option<IngestionLog> {
        self.state
            .read()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.log.kb_id == kb_id && entry.log.id == log_id)
            .map(|entry| entry.log.clone())
    }

    /// Look one log up by id alone (`rerun_agent` resolves the document from the
    /// log before it knows the dataset).
    pub fn find(&self, log_id: &str) -> Option<IngestionLog> {
        self.state
            .read()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.log.id == log_id)
            .map(|entry| entry.log.clone())
    }

    pub fn list_for_kb(&self, kb_id: &str) -> Vec<IngestionLog> {
        self.state
            .read()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| entry.log.kb_id == kb_id)
            .map(|entry| entry.log.clone())
            .collect()
    }

    /// Replace the stored DSL of one log (the rerun endpoint rewrites it with
    /// the caller's edited canvas plus the requested `path`).
    pub fn update_dsl(&self, log_id: &str, dsl: serde_json::Value) -> anyhow::Result<bool> {
        let _save_guard = self.save_lock.lock().unwrap();
        let updated = {
            let mut state = self.state.write().unwrap();
            let matches = state
                .entries
                .iter()
                .filter(|entry| entry.log.id == log_id)
                .count();
            if matches == 0 {
                false
            } else {
                let shared = (matches > 1).then(|| dsl.clone());
                let mut owned = Some(dsl);
                let mut changed = Vec::with_capacity(matches);
                for (index, entry) in state.entries.iter_mut().enumerate() {
                    if entry.log.id != log_id {
                        continue;
                    }
                    entry.log.dsl = match &shared {
                        Some(value) => value.clone(),
                        None => owned.take().expect("single matching log"),
                    };
                    entry.log.update_time = now_ms();
                    entry.log.update_date = now_date();
                    changed.push(index);
                }
                // Re-measure only the changed row(s) and adjust the running
                // byte total instead of cloning/serializing the whole table.
                for index in changed {
                    let new_bytes = serialized_log_size(&state.entries[index].log)?;
                    state.total_bytes = state
                        .total_bytes
                        .saturating_sub(state.entries[index].bytes)
                        + new_bytes;
                    state.entries[index].bytes = new_bytes;
                }
                enforce_global_limits(&mut state, self.global_limit, self.global_bytes);
                true
            }
        };
        if updated {
            self.persist_snapshot()?;
        }
        Ok(updated)
    }
}

impl Default for IngestionLogStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

fn snapshot_bytes(entries: &[LogEntry]) -> anyhow::Result<Vec<u8>> {
    Ok(serde_json::to_vec_pretty(&IngestionSnapshotRef {
        ingestion_logs: SnapshotLogs(entries),
    })?)
}

fn apply_removals(state: &mut LogState, remove: &[bool]) {
    let mut removed_bytes = 0usize;
    let mut index = 0usize;
    state.entries.retain(|entry| {
        let drop_entry = remove.get(index).copied().unwrap_or(false);
        index += 1;
        if drop_entry {
            removed_bytes += entry.bytes;
        }
        !drop_entry
    });
    state.total_bytes = state.total_bytes.saturating_sub(removed_bytes);
}

/// Keep the latest `limit` rows for one dataset (upstream
/// `PIPELINE_OPERATION_LOG_LIMIT`); `limit == 0` clears that dataset's rows.
fn prune_for_kb(state: &mut LogState, kb_id: &str, limit: usize) {
    let matching: Vec<usize> = state
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.log.kb_id == kb_id)
        .map(|(index, _)| index)
        .collect();
    if matching.is_empty() {
        return;
    }
    let mut remove = vec![false; state.entries.len()];
    let mut remove_any = false;
    if limit == 0 {
        for index in matching {
            remove[index] = true;
            remove_any = true;
        }
    } else if matching.len() > limit {
        let mut order = matching;
        // Newest first: create_time descending, later insertion wins ties.
        order.sort_by(|&left, &right| {
            state.entries[right]
                .log
                .create_time
                .cmp(&state.entries[left].log.create_time)
                .then(right.cmp(&left))
        });
        for index in order.into_iter().skip(limit) {
            remove[index] = true;
            remove_any = true;
        }
    }
    if remove_any {
        apply_removals(state, &remove);
    }
}

/// Enforce the cross-dataset global row and byte caps, always dropping the
/// oldest rows first by `create_time` (earlier insertion breaks ties). At least
/// the newest row is retained so a freshly recorded log is never lost even if
/// it alone exceeds the byte cap.
fn enforce_global_limits(state: &mut LogState, global_limit: usize, global_bytes: usize) {
    let len = state.entries.len();
    if len == 0 {
        state.total_bytes = 0;
        return;
    }
    let mut remove = vec![false; len];
    let mut remove_any = false;
    let mut remaining = len;
    let mut bytes = state.total_bytes;
    let mut order: Vec<usize> = (0..len).collect();
    // Oldest first: create_time ascending, earlier insertion breaks ties.
    order.sort_by(|&left, &right| {
        state.entries[left]
            .log
            .create_time
            .cmp(&state.entries[right].log.create_time)
            .then(left.cmp(&right))
    });
    let count_excess = if global_limit == 0 {
        len
    } else {
        len.saturating_sub(global_limit)
    };
    for index in order.iter().copied().take(count_excess) {
        if remove[index] {
            continue;
        }
        remove[index] = true;
        remove_any = true;
        remaining -= 1;
        bytes = bytes.saturating_sub(state.entries[index].bytes);
    }
    if global_limit > 0 {
        for index in order {
            if bytes <= global_bytes || remaining <= 1 {
                break;
            }
            if remove[index] {
                continue;
            }
            remove[index] = true;
            remove_any = true;
            remaining -= 1;
            bytes = bytes.saturating_sub(state.entries[index].bytes);
        }
    }
    if remove_any {
        apply_removals(state, &remove);
    }
}

struct HeapLog {
    create_time: u64,
    seq: u64,
    entry: LogEntry,
}

impl PartialEq for HeapLog {
    fn eq(&self, other: &Self) -> bool {
        self.create_time == other.create_time && self.seq == other.seq
    }
}

impl Eq for HeapLog {}

impl PartialOrd for HeapLog {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapLog {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.create_time
            .cmp(&other.create_time)
            .then(self.seq.cmp(&other.seq))
    }
}

/// Streaming loader state: keeps only the newest rows within the global count
/// and byte caps while the snapshot array is deserialized, so a legacy large
/// `ingestion_logs.json` never materializes in memory in full.
struct BoundedLogs {
    heap: BinaryHeap<Reverse<HeapLog>>,
    total_bytes: usize,
    next_seq: u64,
    global_limit: usize,
    global_bytes: usize,
    trimmed: bool,
}

impl BoundedLogs {
    fn new(global_limit: usize, global_bytes: usize) -> Self {
        Self {
            heap: BinaryHeap::new(),
            total_bytes: 0,
            next_seq: 0,
            global_limit,
            global_bytes,
            trimmed: false,
        }
    }

    fn push(&mut self, log: IngestionLog) -> anyhow::Result<()> {
        let bytes = serialized_log_size(&log)?;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.total_bytes += bytes;
        self.heap.push(Reverse(HeapLog {
            create_time: log.create_time,
            seq,
            entry: LogEntry { log, bytes },
        }));
        self.enforce_limits();
        Ok(())
    }

    fn enforce_limits(&mut self) {
        if self.global_limit == 0 {
            if !self.heap.is_empty() {
                self.heap.clear();
                self.total_bytes = 0;
                self.trimmed = true;
            }
            return;
        }
        while self.heap.len() > self.global_limit {
            let Some(Reverse(oldest)) = self.heap.pop() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(oldest.entry.bytes);
            self.trimmed = true;
        }
        while self.total_bytes > self.global_bytes && self.heap.len() > 1 {
            let Some(Reverse(oldest)) = self.heap.pop() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(oldest.entry.bytes);
            self.trimmed = true;
        }
    }

    fn finish(self) -> (LogState, bool) {
        let trimmed = self.trimmed;
        let mut retained: Vec<(u64, LogEntry)> = self
            .heap
            .into_iter()
            .map(|Reverse(item)| (item.seq, item.entry))
            .collect();
        retained.sort_by_key(|(seq, _)| *seq);
        let entries: Vec<LogEntry> = retained.into_iter().map(|(_, entry)| entry).collect();
        let total_bytes = entries.iter().map(|entry| entry.bytes).sum();
        (
            LogState {
                entries,
                total_bytes,
            },
            trimmed,
        )
    }
}

struct BoundedLogsSeed<'a> {
    logs: &'a mut BoundedLogs,
}

impl<'de> DeserializeSeed<'de> for BoundedLogsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_seq(BoundedLogsVisitor { logs: self.logs })
    }
}

struct BoundedLogsVisitor<'a> {
    logs: &'a mut BoundedLogs,
}

impl<'de> Visitor<'de> for BoundedLogsVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a list of ingestion logs")
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(log) = sequence.next_element::<IngestionLog>()? {
            self.logs.push(log).map_err(de::Error::custom)?;
        }
        Ok(())
    }
}

struct SnapshotSeed {
    global_limit: usize,
    global_bytes: usize,
}

impl<'de> DeserializeSeed<'de> for SnapshotSeed {
    type Value = (LogState, bool);

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(SnapshotVisitor {
            global_limit: self.global_limit,
            global_bytes: self.global_bytes,
        })
    }
}

struct SnapshotVisitor {
    global_limit: usize,
    global_bytes: usize,
}

impl<'de> Visitor<'de> for SnapshotVisitor {
    type Value = (LogState, bool);

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("an ingestion log snapshot object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut logs = BoundedLogs::new(self.global_limit, self.global_bytes);
        let mut seen = false;
        while let Some(key) = map.next_key::<String>()? {
            if key == "ingestion_logs" {
                if seen {
                    return Err(de::Error::duplicate_field("ingestion_logs"));
                }
                seen = true;
                map.next_value_seed(BoundedLogsSeed { logs: &mut logs })?;
            } else {
                let _: IgnoredAny = map.next_value()?;
            }
        }
        if !seen {
            return Err(de::Error::missing_field("ingestion_logs"));
        }
        Ok(logs.finish())
    }
}

fn load_state(
    path: &FsPath,
    global_limit: usize,
    global_bytes: usize,
) -> anyhow::Result<(LogState, bool)> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("Failed to read ingestion logs '{}':", path.display()))?;
    let mut deserializer = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    let state = SnapshotSeed {
        global_limit,
        global_bytes,
    }
    .deserialize(&mut deserializer)
    .with_context(|| format!("Failed to parse ingestion logs '{}':", path.display()))?;
    deserializer
        .end()
        .with_context(|| format!("Failed to parse ingestion logs '{}':", path.display()))?;
    Ok(state)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or_default()
}

fn now_date() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Bound the outputs embedded in a dataflow-result DSL. The pipeline already
/// trims its own stage outputs, but failed runs and external callers can hand
/// `build_parse_dsl` arbitrary text/chunk payloads; enforce the same preview
/// contract here so a log row can never re-inflate to the full document.
fn sanitize_stage_outputs(outputs: &serde_json::Value) -> serde_json::Value {
    let Some(source) = outputs.as_object() else {
        return outputs.clone();
    };
    let mut sanitized = serde_json::Map::with_capacity(source.len());
    for (key, value) in source {
        match key.as_str() {
            "text" | "html" | "markdown" => {
                let Some(entry) = value.as_object() else {
                    sanitized.insert(key.clone(), value.clone());
                    continue;
                };
                let mut clean = serde_json::Map::with_capacity(entry.len() + 2);
                for (field, field_value) in entry {
                    if field == "value"
                        && let Some(text) = field_value.as_str()
                    {
                        let (preview, truncated) = crate::pipeline::preview_text(
                            text,
                            crate::pipeline::STAGE_TEXT_PREVIEW_BYTES,
                        );
                        clean.insert(field.clone(), serde_json::Value::String(preview.to_owned()));
                        if truncated {
                            clean.insert("truncated".into(), serde_json::Value::Bool(true));
                            clean.insert(
                                "original_bytes".into(),
                                serde_json::json!(text.len()),
                            );
                        }
                        continue;
                    }
                    clean.insert(field.clone(), field_value.clone());
                }
                sanitized.insert(key.clone(), serde_json::Value::Object(clean));
            }
            "chunks" => {
                let Some(chunks) = value.as_object() else {
                    sanitized.insert(key.clone(), value.clone());
                    continue;
                };
                let mut clean_chunks = serde_json::Map::with_capacity(chunks.len() + 3);
                let mut preview_count = None;
                let mut total = None;
                let mut content_truncated = false;
                for (field, field_value) in chunks {
                    if field == "value"
                        && let Some(items) = field_value.as_array()
                    {
                        total = Some(items.len());
                        let preview_items: Vec<serde_json::Value> = items
                            .iter()
                            .take(crate::pipeline::STAGE_CHUNK_PREVIEW_COUNT)
                            .map(|item| {
                                let Some(object) = item.as_object() else {
                                    return item.clone();
                                };
                                let mut clean_item =
                                    serde_json::Map::with_capacity(object.len() + 2);
                                for (item_field, item_value) in object {
                                    if (item_field == "content" || item_field == "text")
                                        && let Some(text) = item_value.as_str()
                                    {
                                        let (preview, truncated) = crate::pipeline::preview_text(
                                            text,
                                            crate::pipeline::STAGE_CHUNK_CONTENT_PREVIEW_BYTES,
                                        );
                                        clean_item.insert(
                                            item_field.clone(),
                                            serde_json::Value::String(preview.to_owned()),
                                        );
                                        if truncated {
                                            content_truncated = true;
                                            clean_item.insert(
                                                "content_truncated".into(),
                                                serde_json::Value::Bool(true),
                                            );
                                            clean_item.insert(
                                                "content_bytes".into(),
                                                serde_json::json!(text.len()),
                                            );
                                        }
                                        continue;
                                    }
                                    clean_item.insert(item_field.clone(), item_value.clone());
                                }
                                serde_json::Value::Object(clean_item)
                            })
                            .collect();
                        preview_count = Some(preview_items.len());
                        clean_chunks.insert(field.clone(), serde_json::Value::Array(preview_items));
                        continue;
                    }
                    clean_chunks.insert(field.clone(), field_value.clone());
                }
                if let Some(preview_count) = preview_count {
                    clean_chunks.insert("preview_count".into(), serde_json::json!(preview_count));
                    if let Some(total) = total.filter(|total| *total > preview_count) {
                        clean_chunks.insert("total".into(), serde_json::json!(total));
                        clean_chunks.insert("truncated".into(), serde_json::Value::Bool(true));
                    }
                    if content_truncated {
                        clean_chunks
                            .insert("content_truncated".into(), serde_json::Value::Bool(true));
                    }
                }
                sanitized.insert(key.clone(), serde_json::Value::Object(clean_chunks));
            }
            _ => {
                sanitized.insert(key.clone(), value.clone());
            }
        }
    }
    serde_json::Value::Object(sanitized)
}

/// Turn one parse run into the DSL the dataflow-result page consumes:
/// `graph.nodes` (timeline, `data.name` is the node title), `graph.edges`,
/// `components[key] = {obj: {component_name, params: {outputs}}, upstream,
/// downstream}` and `path` (execution order).
pub fn build_parse_dsl(report: &PipelineReport, file_name: &str) -> serde_json::Value {
    let mut nodes: Vec<serde_json::Value> = Vec::new();
    let mut edges: Vec<serde_json::Value> = Vec::new();
    let mut components = serde_json::Map::new();
    let mut path: Vec<serde_json::Value> = Vec::new();
    let mut previous: Option<&str> = None;
    for stage in &report.stages {
        let outputs = sanitize_stage_outputs(&stage.outputs);
        nodes.push(serde_json::json!({
            "id": stage.id,
            "type": format!("{}Node", stage.component),
            "data": {"name": stage.title},
            "position": {"x": 0, "y": 0},
        }));
        if let Some(source) = previous {
            edges.push(serde_json::json!({"source": source, "target": stage.id}));
        }
        let downstream: Vec<serde_json::Value> = report
            .stages
            .iter()
            .skip_while(|candidate| candidate.id != stage.id)
            .skip(1)
            .take(1)
            .map(|candidate| serde_json::Value::String(candidate.id.to_string()))
            .collect();
        components.insert(
            stage.id.to_string(),
            serde_json::json!({
                "obj": {
                    "component_name": stage.component,
                    "params": {
                        "outputs": outputs,
                        "_elapsed_time": {
                            "type": "number",
                            "value": stage.elapsed_seconds
                        },
                    },
                },
                "upstream": previous.map(|id| vec![id]).unwrap_or_default(),
                "downstream": downstream,
            }),
        );
        path.push(serde_json::Value::String(stage.id.to_string()));
        previous = Some(stage.id);
    }
    serde_json::json!({
        "path": path,
        "graph": {"nodes": nodes, "edges": edges},
        "components": components,
        "globals": {"sys.filename": file_name},
    })
}

/// Record one finished parse run. Called by the document-parse task with the
/// report the pipeline produced.
#[allow(clippy::too_many_arguments)]
pub fn record_parse_run(
    state: &AppState,
    tenant_id: &str,
    kb_id: &str,
    document_id: &str,
    document_name: &str,
    parser_id: &str,
    report: &PipelineReport,
    operation_status: &str,
    progress_msg: &str,
) -> anyhow::Result<IngestionLog> {
    let now = now_ms();
    let suffix = std::path::Path::new(document_name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    // v0.27.2 Go backend records which built-in pipeline served the document
    // (parser_id is the registry id; "naive" is the legacy alias of "general").
    // The dataflow-result page prints this title above the timeline.
    let canonical_parser = crate::api::dataset_api::canonical_chunk_method(parser_id);
    let (pipeline_id, pipeline_title) = match crate::pipeline::builtin::get(canonical_parser) {
        Some(pipeline) => (pipeline.id.to_string(), pipeline.title.clone()),
        None => (String::new(), parser_id.to_string()),
    };
    let log = IngestionLog {
        id: uuid::Uuid::new_v4().to_string(),
        tenant_id: tenant_id.to_string(),
        kb_id: kb_id.to_string(),
        document_id: document_id.to_string(),
        document_name: document_name.to_string(),
        document_suffix: suffix.clone(),
        document_type: suffix,
        parser_id: parser_id.to_string(),
        pipeline_id,
        pipeline_title,
        source_from: "upload".into(),
        dsl: build_parse_dsl(report, document_name),
        progress: 1.0,
        progress_msg: progress_msg.to_string(),
        operation_status: operation_status.to_string(),
        status: "1".into(),
        task_type: default_task_type(),
        avatar: String::new(),
        log_type: default_log_type(),
        process_begin_at: now,
        process_duration: report.total_seconds(),
        create_time: now,
        create_date: now_date(),
        update_time: now,
        update_date: now_date(),
    };
    state.ingestion_logs.insert(log)
}

/// Query string of `list_ingestion_logs`. Upstream reads `page`/`page_size`
/// with `0` defaults, `orderby=create_time`, `desc=true`,
/// `log_type=dataset`, repeated `operation_status` values and the two date
/// bounds.
#[derive(Debug, Default, Deserialize)]
pub struct IngestionLogQuery {
    #[serde(default)]
    pub page: Option<String>,
    #[serde(default)]
    pub page_size: Option<String>,
    #[serde(default)]
    pub orderby: Option<String>,
    #[serde(default)]
    pub desc: Option<String>,
    #[serde(default)]
    pub operation_status: Option<String>,
    #[serde(default)]
    pub create_date_from: Option<String>,
    #[serde(default)]
    pub create_date_to: Option<String>,
    #[serde(default)]
    pub log_type: Option<String>,
    #[serde(default)]
    pub keywords: Option<String>,
}

/// Upstream PipelineOperationLog attributes accepted as an orderby value.
const ORDERBY_FIELDS: [&str; 25] = [
    "id",
    "document_id",
    "tenant_id",
    "kb_id",
    "pipeline_id",
    "pipeline_title",
    "parser_id",
    "document_name",
    "document_suffix",
    "document_type",
    "source_from",
    "progress",
    "progress_msg",
    "process_begin_at",
    "process_duration",
    "dsl",
    "task_type",
    "operation_status",
    "avatar",
    "status",
    "create_time",
    "create_date",
    "update_time",
    "update_date",
    "log_type",
];

/// Upstream validate_rest_api_page: unparseable or < 1 silently falls back to page 1.
fn rest_api_page(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value >= 1)
        .map(|value| value as usize)
        .unwrap_or(1)
}

/// Upstream validate_rest_api_page_size: unparseable or < 1 falls back to 30 and a
/// value above the public maximum raises the argument error the route reports verbatim.
fn rest_api_page_size(raw: Option<&str>) -> Result<usize, String> {
    match raw.and_then(|value| value.trim().parse::<i64>().ok()) {
        None => Ok(30),
        Some(value) if value < 1 => Ok(30),
        Some(value) if value > 100 => Err("page_size must be less than or equal to 100".into()),
        Some(value) => Ok(value as usize),
    }
}

/// Upstream `get_data_error_result(message=…)` — HTTP 200 with `RetCode.DATA_ERROR`
/// (business code 102) and no data key.
fn data_error(message: impl AsRef<str>) -> Response {
    let message = message.as_ref();
    Json(serde_json::json!({ "code": 102, "message": message })).into_response()
}

/// `get_error_argument_result`: HTTP 200 + code 101.
fn argument_error(message: impl AsRef<str>) -> Response {
    let message = message.as_ref();
    Json(serde_json::json!({ "code": 101, "message": message })).into_response()
}

/// `get_result`: `{code:0, data}`, no message key on success.
fn ok(data: serde_json::Value) -> Response {
    Json(serde_json::json!({ "code": 0, "data": data })).into_response()
}

fn dataset_log_json(log: &IngestionLog) -> serde_json::Value {
    serde_json::json!({
        "id": log.id,
        "tenant_id": log.tenant_id,
        "kb_id": log.kb_id,
        "progress": log.progress,
        "progress_msg": log.progress_msg,
        "process_begin_at": log.process_begin_at,
        "process_duration": log.process_duration,
        "task_type": log.task_type,
        "operation_status": log.operation_status,
        "avatar": log.avatar,
        "status": log.status,
        "create_time": log.create_time,
        "create_date": log.create_date,
        "update_time": log.update_time,
        "update_date": log.update_date,
    })
}

fn file_log_json(log: &IngestionLog) -> serde_json::Value {
    serde_json::json!({
        "id": log.id,
        "document_id": log.document_id,
        "tenant_id": log.tenant_id,
        "kb_id": log.kb_id,
        "pipeline_id": log.pipeline_id,
        "pipeline_title": log.pipeline_title,
        "parser_id": log.parser_id,
        "document_name": log.document_name,
        "document_suffix": log.document_suffix,
        "document_type": log.document_type,
        "source_from": log.source_from,
        "progress": log.progress,
        "progress_msg": log.progress_msg,
        "process_begin_at": log.process_begin_at,
        "process_duration": log.process_duration,
        "dsl": log.dsl,
        "task_type": log.task_type,
        "operation_status": log.operation_status,
        "avatar": log.avatar,
        "status": log.status,
        "create_time": log.create_time,
        "create_date": log.create_date,
        "update_time": log.update_time,
        "update_date": log.update_date,
    })
}

fn kb_accessible(state: &AppState, auth: &AuthContext, kb_id: &str) -> bool {
    state
        .kbs
        .can_read(kb_id, &auth.user_id, auth.is_admin, |tenant_id, user_id| {
            state.tenants.is_member(tenant_id, user_id)
        })
}

/// `GET /api/v1/datasets/{dataset_id}/ingestions` — `{total, logs}`.
pub async fn list_ingestion_logs(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(dataset_id): Path<String>,
    Query(query): Query<IngestionLogQuery>,
) -> Response {
    if dataset_id.is_empty() {
        return data_error("Lack of \"Dataset ID\"");
    }
    // Upstream list_ingestion_logs / get_ingestion_log answer the bare string
    // "no authorization" here (the summary route uses the user-facing sentence).
    if !kb_accessible(&state, &auth, &dataset_id) {
        return data_error("no authorization");
    }
    let log_type = query
        .log_type
        .clone()
        .unwrap_or_else(|| "dataset".to_string());
    if log_type != "dataset" && log_type != "file" {
        return data_error("Invalid \"log_type\", expected \"dataset\" or \"file\"");
    }
    let page = rest_api_page(query.page.as_deref());
    let page_size = match rest_api_page_size(query.page_size.as_deref()) {
        Ok(size) => size,
        Err(message) => return argument_error(message),
    };
    let desc = query
        .desc
        .as_deref()
        .is_none_or(|value| !value.eq_ignore_ascii_case("false"));
    let orderby = query
        .orderby
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "create_time".to_string());
    // PipelineOperationLogService.getter_by raises an AttributeError for an unknown
    // attribute, which the route's generic handler turns into "Internal server error".
    if !ORDERBY_FIELDS.contains(&orderby.as_str()) {
        return data_error("Internal server error");
    }
    let statuses: Vec<String> = query
        .operation_status
        .as_deref()
        .map(|value| {
            value
                .split(',')
                .map(|item| item.trim().to_lowercase())
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let keywords = query
        .keywords
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let mut logs: Vec<IngestionLog> = state
        .ingestion_logs
        .list_for_kb(&dataset_id)
        .into_iter()
        .filter(|log| log.log_type == log_type)
        .filter(|log| statuses.is_empty() || statuses.contains(&log.operation_status))
        .filter(|log| {
            keywords
                .as_ref()
                .is_none_or(|keywords| log.document_name.to_lowercase().contains(keywords))
        })
        .filter(|log| {
            query
                .create_date_from
                .as_deref()
                .filter(|value| !value.is_empty())
                .is_none_or(|from| log.create_date.as_str() >= from)
        })
        .filter(|log| {
            query
                .create_date_to
                .as_deref()
                .filter(|value| !value.is_empty())
                .is_none_or(|to| log.create_date.as_str() <= to)
        })
        .collect();
    logs.sort_by(|left, right| {
        let ordering = match orderby.as_str() {
            "update_time" => left.update_time.cmp(&right.update_time),
            "process_begin_at" => left.process_begin_at.cmp(&right.process_begin_at),
            "process_duration" => left
                .process_duration
                .partial_cmp(&right.process_duration)
                .unwrap_or(std::cmp::Ordering::Equal),
            "progress" => left
                .progress
                .partial_cmp(&right.progress)
                .unwrap_or(std::cmp::Ordering::Equal),
            "document_name" => left.document_name.cmp(&right.document_name),
            "document_suffix" => left.document_suffix.cmp(&right.document_suffix),
            "document_type" => left.document_type.cmp(&right.document_type),
            "parser_id" => left.parser_id.cmp(&right.parser_id),
            "pipeline_id" => left.pipeline_id.cmp(&right.pipeline_id),
            "pipeline_title" => left.pipeline_title.cmp(&right.pipeline_title),
            "source_from" => left.source_from.cmp(&right.source_from),
            "task_type" => left.task_type.cmp(&right.task_type),
            "operation_status" => left.operation_status.cmp(&right.operation_status),
            "status" => left.status.cmp(&right.status),
            "progress_msg" => left.progress_msg.cmp(&right.progress_msg),
            "create_date" => left.create_date.cmp(&right.create_date),
            "update_date" => left.update_date.cmp(&right.update_date),
            "tenant_id" => left.tenant_id.cmp(&right.tenant_id),
            "kb_id" => left.kb_id.cmp(&right.kb_id),
            "document_id" => left.document_id.cmp(&right.document_id),
            "avatar" => left.avatar.cmp(&right.avatar),
            _ => left.create_time.cmp(&right.create_time),
        };
        if desc { ordering.reverse() } else { ordering }
    });
    let total = logs.len();
    let start = page.saturating_sub(1) * page_size;
    let rows: Vec<serde_json::Value> = logs
        .into_iter()
        .skip(start)
        .take(page_size)
        .map(|log| {
            if log_type == "dataset" {
                dataset_log_json(&log)
            } else {
                file_log_json(&log)
            }
        })
        .collect();
    ok(serde_json::json!({ "total": total, "logs": rows }))
}

/// `GET /api/v1/datasets/{dataset_id}/ingestions/{log_id}` — the full file-level field
/// set (a superset of the dataset-level one), including the `dsl` the dataflow-result
/// page renders.
pub async fn get_ingestion_log(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path((dataset_id, log_id)): Path<(String, String)>,
) -> Response {
    if dataset_id.is_empty() {
        return data_error("Lack of \"Dataset ID\"");
    }
    if !kb_accessible(&state, &auth, &dataset_id) {
        return data_error("no authorization");
    }
    match state.ingestion_logs.get(&dataset_id, &log_id) {
        Some(log) => {
            let mut row = file_log_json(&log);
            row["dsl"] = log.dsl.clone();
            ok(row)
        }
        None => data_error("Log not found"),
    }
}

/// `GET /api/v1/datasets/{dataset_id}/ingestions/summary` —
/// `{doc_num, chunk_num, token_num, status}` where `status` counts the
/// documents in each `TaskStatus` bucket (`get_parsing_status_by_kb_ids`).
pub async fn get_ingestion_summary(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(dataset_id): Path<String>,
) -> Response {
    if dataset_id.is_empty() {
        return data_error("Lack of \"Dataset ID\"");
    }
    if !kb_accessible(&state, &auth, &dataset_id) {
        return data_error(format!(
            "User '{}' lacks permission for dataset '{}'",
            auth.user_id, dataset_id
        ));
    }
    let Some(kb) = state.kbs.get(&dataset_id) else {
        return data_error("Invalid Dataset ID");
    };
    let mut status = serde_json::json!({
        "unstart_count": 0,
        "running_count": 0,
        "cancel_count": 0,
        "done_count": 0,
        "fail_count": 0,
    });
    for doc in state.docs.list(&dataset_id) {
        let bucket = match doc.run.as_str() {
            "UNSTARTED" | "0" => "unstart_count",
            "RUNNING" | "1" => "running_count",
            "CANCEL" | "2" => "cancel_count",
            "DONE" | "3" => "done_count",
            "FAILED" | "4" => "fail_count",
            _ => "unstart_count",
        };
        let current = status[bucket].as_i64().unwrap_or_default();
        status[bucket] = serde_json::json!(current + 1);
    }
    let token_num: usize = state
        .engine
        .read()
        .unwrap()
        .to_vec()
        .iter()
        .filter(|chunk| chunk.metadata.get("kb_id").map(String::as_str) == Some(&dataset_id))
        .map(|chunk| chunk.token_count)
        .sum();
    ok(serde_json::json!({
        "doc_num": kb.doc_count,
        "chunk_num": kb.chunk_count,
        "token_num": token_num,
        "status": status,
    }))
}

/// `POST /api/v1/agents/rerun` — `agent_api.py::rerun_agent`. The body carries
/// the edited canvas (`dsl`) and the component to re-run
/// (`component_id`); upstream clears the document's chunks and queues the
/// dataflow again. RayRAG stores the edited DSL on the log and re-parses the
/// document, which is what the flow does for a file-level log.
#[derive(Debug, Deserialize)]
pub struct RerunRequest {
    pub id: String,
    #[serde(default)]
    pub dsl: serde_json::Value,
    #[serde(default)]
    pub component_id: String,
}

pub async fn rerun_agent(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<RerunRequest>,
) -> Response {
    let Some(log) = state.ingestion_logs.find(&body.id) else {
        return data_error("Document not found.");
    };
    if !kb_accessible(&state, &auth, &log.kb_id) {
        return data_error("Document not found.");
    }
    let Some(document) = state.docs.get(&log.document_id) else {
        return data_error("Document not found.");
    };
    if document.progress > 0.0 && document.progress < 1.0 {
        return data_error(format!("`{}` is processing...", document.name));
    }
    // Upstream rewrites the log's DSL with `dsl["path"] = [component_id]`.
    let mut dsl = body.dsl.clone();
    if !body.component_id.is_empty() {
        dsl["path"] = serde_json::json!([body.component_id]);
    }
    if dsl.is_null() {
        dsl = log.dsl.clone();
    }
    if let Err(error) = state.ingestion_logs.update_dsl(&log.id, dsl) {
        return data_error(error.to_string());
    }
    // Re-queue the document exactly like `/datasets/{kb}/documents/{doc}/reparse`.
    match crate::api::document::enqueue_document_processing(
        state,
        &auth.user_id,
        document,
        crate::api::features::TASK_PRIORITY_HIGH,
    ) {
        Ok(task_id) => {
            Json(serde_json::json!({ "code": 0, "data": true, "task_id": task_id })).into_response()
        }
        Err(error) => data_error(error.to_string()),
    }
}


