//! Embedding pipeline — hybrid: cloud API + local Candle fallback.
//!
//! Three modes:
//! 1. `openai` — cloud API (OpenAI/MiniMax/Qwen/vLLM)
//! 2. `candle`  — local model (offline/privacy)
//! 3. `hybrid`  — try cloud first, fall back to local

pub mod candle;
pub mod openai;
mod vertex_embed;

pub use candle::{CandleConfig, CandleEmbedder, PoolingStrategy};
pub use openai::OpenAIEmbedder;

use crate::{Chunk, Result};
use std::sync::Arc;



/// Batch size for an embedder with no provider-specific value: RAGFlow's
/// OpenAI-compatible encoders call `_batched_encode` with a per-provider batch
/// size (OpenAI 16, LocalAI 4, others 10+) instead of posting every chunk at
/// once. Sending a whole 300-chunk document in one request is rejected by OpenAI
/// (batch limit) and exceeds a local llama.cpp context, which then stalls the parse.
/// `RAYRAG_EMBED_BATCH_SIZE` overrides the default; the value is clamped to 1..=256.
pub fn embedding_batch_size() -> usize {
    embedding_batch_size_for(8)
}

/// Batch size for a provider whose upstream encoder uses `provider_default`
/// texts per request (for example Mistral and Gemini use 16).
/// `RAYRAG_EMBED_BATCH_SIZE` still overrides the provider default; the value is
/// clamped to 1..=256.
pub fn embedding_batch_size_for(provider_default: usize) -> usize {
    std::env::var("RAYRAG_EMBED_BATCH_SIZE")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(provider_default.max(1))
        .min(256)
}

/// Parse RAGFlow's `MAX_CONCURRENT_CHUNK_BUILDERS` (default 1): how many
/// embedding batches may be in flight at once. Invalid text is reported and
/// falls back to 1; values below 1 clamp to 1.
pub fn parse_embedding_concurrency(value: Option<&str>) -> anyhow::Result<Option<usize>> {
    match value.map(str::trim).filter(|text| !text.is_empty()) {
        None => Ok(None),
        Some(text) => {
            let parsed = text.parse::<i64>().map_err(|error| {
                anyhow::anyhow!(
                    "Invalid MAX_CONCURRENT_CHUNK_BUILDERS {text:?}: {error}. Expected a positive integer (default 1)."
                )
            })?;
            Ok(Some(parsed.max(1) as usize))
        }
    }
}

/// Effective embedding-batch concurrency for ingestion.
pub fn embedding_concurrency() -> usize {
    let raw = std::env::var("MAX_CONCURRENT_CHUNK_BUILDERS").ok();
    match parse_embedding_concurrency(raw.as_deref()) {
        Ok(Some(value)) => value,
        Ok(None) => 1,
        Err(error) => {
            tracing::error!("{error}; falling back to 1");
            1
        }
    }
}

/// Embedding model trait.
#[async_trait::async_trait]
pub trait Embedder: Send + Sync {
    /// Generate embeddings for a batch of text chunks.
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;

    /// Embed a single search query. Providers with distinct query/document
    /// input types (Cohere `search_query`, Voyage `query`, Bedrock Cohere) use
    /// this so retrieval matches upstream `encode_queries`; the default reuses
    /// `embed`.
    async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        let mut vectors = self.embed(&[text]).await?;
        Ok(vectors.drain(..).next().unwrap_or_default())
    }

    /// Number of texts sent per provider request by [`Embedder::embed_texts`]
    /// and [`Embedder::embed_chunks`]. Defaults to [`embedding_batch_size`];
    /// providers whose upstream encoder batches a different number of inputs
    /// override it (Mistral and Gemini use 16).
    fn batch_size(&self) -> usize {
        embedding_batch_size()
    }

    /// Embed a list of texts in provider-sized batches, preserving order.
    ///
    /// This is the same `_batched_encode` contract as RAGFlow: callers that hold
    /// more than one provider batch (ingestion, the OpenAI-compatible proxy) go
    /// through it instead of posting every input in one request.
    async fn embed_texts(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let batch_size = self.batch_size();
        let batches = texts.len().div_ceil(batch_size);
        let concurrency = embedding_concurrency().min(batches.max(1));
        let mut ordered: Vec<(usize, Vec<Vec<f32>>)> = Vec::with_capacity(batches);
        if concurrency <= 1 {
            for (index, batch) in texts.chunks(batch_size).enumerate() {
                let vectors = self.embed(batch).await.map_err(|error| {
                    anyhow::anyhow!(
                        "Embedding request for batch {}/{batches} ({} texts) failed: {error}",
                        index + 1,
                        batch.len()
                    )
                })?;
                if vectors.len() != batch.len() {
                    anyhow::bail!(
                        "Embedding backend returned {} vectors for batch {}/{batches} of {} texts. Check the embedding provider API URL, credentials, model and output dimensions in Models and dataset Configuration, then parse again.",
                        vectors.len(),
                        index + 1,
                        batch.len()
                    );
                }
                tracing::debug!(
                    batch = index + 1,
                    batches,
                    texts = batch.len(),
                    "embedded batch"
                );
                ordered.push((index + 1, vectors));
            }
        } else {
            for window_start in (0..batches).step_by(concurrency) {
                let window_end = (window_start + concurrency).min(batches);
                let futures = (window_start..window_end).map(|index| {
                    let start = index * batch_size;
                    let end = (start + batch_size).min(texts.len());
                    let batch = &texts[start..end];
                    async move {
                        let vectors = self.embed(batch).await.map_err(|error| {
                            anyhow::anyhow!(
                                "Embedding request for batch {}/{batches} ({} texts) failed: {error}",
                                index + 1,
                                batch.len()
                            )
                        })?;
                        if vectors.len() != batch.len() {
                            anyhow::bail!(
                                "Embedding backend returned {} vectors for batch {}/{batches} of {} texts. Check the embedding provider API URL, credentials, model and output dimensions in Models and dataset Configuration, then parse again.",
                                vectors.len(),
                                index + 1,
                                batch.len()
                            );
                        }
                        tracing::debug!(
                            batch = index + 1,
                            batches,
                            texts = batch.len(),
                            "embedded batch"
                        );
                        Ok::<(usize, Vec<Vec<f32>>), anyhow::Error>((index + 1, vectors))
                    }
                });
                for result in futures_util::future::join_all(futures).await {
                    ordered.push(result?);
                }
            }
        }
        ordered.sort_by_key(|(index, _)| *index);
        let mut embeddings: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        for (_, vectors) in ordered {
            embeddings.extend(vectors);
        }
        Ok(embeddings)
    }

    /// Embed chunks in-place, setting their `embedding` field.
    async fn embed_chunks(&self, chunks: &mut [Chunk]) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        let texts: Vec<&str> = chunks.iter().map(|c| c.content.as_str()).collect();
        let batch_size = self.batch_size();
        let batches = texts.len().div_ceil(batch_size);
        let started = std::time::Instant::now();
        tracing::info!(
            chunks = texts.len(),
            batch_size,
            batches,
            "embedding chunks"
        );
        let embeddings = self.embed_texts(&texts).await?;
        tracing::info!(
            chunks = chunks.len(),
            batches,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "embedded chunks"
        );
        let guidance = "Check the embedding provider API URL, credentials, model and output dimensions in Models and dataset Configuration, then parse again.";
        if embeddings.len() != chunks.len() {
            anyhow::bail!(
                "Embedding backend returned {} vectors for {} chunks. {guidance}",
                embeddings.len(),
                chunks.len()
            );
        }
        let dimension = embeddings[0].len();
        if dimension == 0 {
            anyhow::bail!("Embedding backend returned an empty vector. {guidance}");
        }
        // Validate the entire batch before changing any chunk.
        for (index, vector) in embeddings.iter().enumerate() {
            if vector.len() != dimension || vector.iter().any(|value| !value.is_finite()) {
                anyhow::bail!(
                    "Embedding backend returned invalid dimensions or non-finite values at chunk {index}. {guidance}"
                );
            }
        }
        for (chunk, embedding) in chunks.iter_mut().zip(embeddings) {
            chunk.embedding = Some(embedding);
        }
        Ok(())
    }
}

/// Shared runtime embedder used by the HTTP server.
pub type SharedEmbedder = Arc<dyn Embedder>;

/// Hybrid embedder: tries cloud API first, falls back to local Candle.
pub struct HybridEmbedder {
    primary: Arc<dyn Embedder>,
    fallback: Arc<dyn Embedder>,
}

impl HybridEmbedder {
    /// Create a hybrid embedder with primary (cloud) and fallback (local).
    pub fn new(primary: Box<dyn Embedder>, fallback: Box<dyn Embedder>) -> Self {
        Self {
            primary: Arc::from(primary),
            fallback: Arc::from(fallback),
        }
    }

    /// Try embedding with primary; if it fails, use fallback.
    async fn embed_or_fallback(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        match self.primary.embed(texts).await {
            Ok(embeddings) => {
                tracing::debug!("Hybrid: cloud API success ({} texts)", texts.len());
                Ok(embeddings)
            }
            Err(e) => {
                tracing::warn!(
                    "Hybrid: cloud API failed ({:?}), falling back to local Candle",
                    e
                );
                self.fallback.embed(texts).await
            }
        }
    }
}

#[async_trait::async_trait]
impl Embedder for HybridEmbedder {
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embed_or_fallback(texts).await
    }

    fn batch_size(&self) -> usize {
        self.primary.batch_size()
    }
}

/// Convenience: create an OpenAI embedder pointing to MiniMax (your RAGFlow setup).
pub fn minimax_embedder(api_key: &str) -> OpenAIEmbedder {
    OpenAIEmbedder::new("https://api.minimaxi.com/v1", api_key, "MiniMax-M3")
}

/// Convenience: create an OpenAI-compatible embedder for any endpoint.
pub fn openai_compatible_embedder(api_base: &str, api_key: &str, model: &str) -> OpenAIEmbedder {
    OpenAIEmbedder::new(api_base, api_key, model)
}

/// Default embedder: Candle with all-MiniLM-L6-v2.
///
/// ⚠️  This WILL download the model from HuggingFace (with mirror fallback).
///     Only call this from the UI download trigger, never from background/pipeline code.
///     For pipeline use, prefer `local_embedder(path)` instead.
#[deprecated(
    since = "0.1.0",
    note = "Use local_embedder() instead — models should be downloaded explicitly via UI"
)]
pub async fn default_embedder() -> Result<Box<dyn Embedder>> {
    let embedder = CandleEmbedder::load(CandleConfig::mini()).await?;
    Ok(Box::new(embedder))
}

/// Candle embedder with local model (no download).
pub async fn local_embedder(path: &str) -> Result<Box<dyn Embedder>> {
    let embedder = CandleEmbedder::load(CandleConfig::from_local(path)).await?;
    Ok(Box::new(embedder))
}

/// Hybrid embedder: MiniMax cloud + local Candle fallback.
///
/// ⚠️  The fallback Candle model WILL be downloaded from HuggingFace.
///     Only call from UI paths, never from background pipelines.
#[deprecated(
    since = "0.1.0",
    note = "Use local_embedder() for pipeline code; models should be pre-downloaded via UI"
)]
pub async fn hybrid_embedder(minimax_api_key: &str) -> Result<HybridEmbedder> {
    let cloud = Box::new(minimax_embedder(minimax_api_key));
    // Note: auto-downloads if model not cached — UI path only
    let local = Box::new(CandleEmbedder::load(CandleConfig::mini()).await?);
    Ok(HybridEmbedder::new(cloud, local))
}

/// The production bridge from the ingestion embedder to the compilation trait.
///
/// The ported navigation, wiki and structure-compilation engines all drive
/// [`crate::structure_compile::EmbeddingBackend`], which had **only test doubles** — the same
/// missing-adapter situation `HarnessChat` was in. This connects them to the embedder the
/// running server already holds (`AppState.embedder`).
///
/// A failure is returned as `Err(String)`; it is never turned into an empty vector, because a
/// caller that receives `Ok(vec![])` would happily write rows with no embedding at all.
pub struct EmbedderBridge {
    embedder: SharedEmbedder,
}

impl EmbedderBridge {
    pub fn new(embedder: SharedEmbedder) -> Self {
        Self { embedder }
    }
}

#[async_trait::async_trait]
impl crate::structure_compile::EmbeddingBackend for EmbedderBridge {
    async fn encode(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let borrowed: Vec<&str> = texts.iter().map(String::as_str).collect();
        let vectors = self
            .embedder
            .embed(&borrowed)
            .await
            .map_err(|error| error.to_string())?;
        if vectors.len() != texts.len() {
            return Err(format!(
                "embedding backend returned {} vector(s) for {} text(s)",
                vectors.len(),
                texts.len()
            ));
        }
        Ok(vectors)
    }
}


