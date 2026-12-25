//! OCR model wrappers for the RAGFlow `rag/llm/ocr_model.py` parser-backed
//! providers.  Each wrapper reuses the production parser client in
//! `crate::parser` / `crate::ocr` instead of re-implementing the wire
//! protocols.

use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;

use super::OcrModel;
use crate::ocr::{OcrClient, PaddleOcrConfig};
use crate::parser::mineru::{MinerUClient, MinerUConfig, MinerURequestOptions};
use crate::parser::mistral_ocr::{
    MAXIMUM_PAGE_NUMBER as MISTRAL_MAXIMUM_PAGE_NUMBER, MistralOcrClient, MistralOcrConfig,
};
use crate::parser::opendataloader::{
    OpenDataLoaderClient, OpenDataLoaderConfig, OpenDataLoaderOptions,
};
use crate::parser::somark::{SoMarkClient, SoMarkConfig};

/// Read a PDF (or image for PaddleOCR) into the upload filename + bytes the
/// parser clients expect.
fn read_input(filepath: &str) -> Result<(String, Vec<u8>)> {
    let data = std::fs::read(filepath)
        .with_context(|| format!("OCR input file cannot be read: {filepath}"))?;
    if data.is_empty() {
        anyhow::bail!("OCR input file is empty: {filepath}");
    }
    let file_name = Path::new(filepath)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("document.pdf")
        .to_string();
    Ok((file_name, data))
}

fn value_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

// ── MinerU ──────────────────────────────────────────────────────────────

/// `ocr_model.MinerUOcrModel` backed by `parser::mineru::MinerUClient`.
pub struct MinerUOcrModel {
    client: MinerUClient,
    model: String,
}

impl std::fmt::Debug for MinerUOcrModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MinerUOcrModel")
            .field("model", &self.model)
            .finish()
    }
}

impl MinerUOcrModel {
    pub fn from_key(key: &str, model: &str, api_base: Option<&str>) -> Result<Self> {
        let config = MinerUConfig::from_ragflow_key(key, api_base)
            .map_err(|error| anyhow::anyhow!("[MinerU] {error}"))?;
        if config.api_url().is_empty() {
            anyhow::bail!(
                "[MinerU] mineru_apiserver is not configured; set MINERU_APISERVER or pass mineru_apiserver in the provider key"
            );
        }
        let client = MinerUClient::new(config).map_err(|error| anyhow::anyhow!("[MinerU] {error}"))?;
        Ok(Self {
            client,
            model: model.to_string(),
        })
    }

}

#[async_trait::async_trait]
impl OcrModel for MinerUOcrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn parse_pdf(&self, filepath: &str) -> Result<String> {
        let (file_name, data) = read_input(filepath)?;
        let output = self
            .client
            .parse_pdf(&file_name, &data, &MinerURequestOptions::default())
            .await
            .map_err(|error| anyhow::anyhow!("[MinerU] {error}"))?;
        Ok(output.content)
    }
}

// ── PaddleOCR ───────────────────────────────────────────────────────────

/// `ocr_model.PaddleOCROcrModel` backed by `ocr::OcrClient`'s async job API.
pub struct PaddleOcrOcrModel {
    client: OcrClient,
    model: String,
}

impl std::fmt::Debug for PaddleOcrOcrModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaddleOcrOcrModel")
            .field("model", &self.model)
            .finish()
    }
}

impl PaddleOcrOcrModel {
    pub fn from_key(key: &str, model: &str, api_base: Option<&str>) -> Result<Self> {
        let config = PaddleOcrConfig::from_ragflow_key(key, api_base)
            .map_err(|error| anyhow::anyhow!("[PaddleOCR] {error}"))?;
        let client = OcrClient::paddleocr(config)
            .map_err(|error| anyhow::anyhow!("[PaddleOCR] {error}"))?;
        Ok(Self {
            client,
            model: model.to_string(),
        })
    }
}

#[async_trait::async_trait]
impl OcrModel for PaddleOcrOcrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn parse_pdf(&self, filepath: &str) -> Result<String> {
        let (file_name, data) = read_input(filepath)?;
        self.client
            .ocr_file(&file_name, &data)
            .await
            .map_err(|error| anyhow::anyhow!("[PaddleOCR] {error}"))
    }
}

// ── OpenDataLoader ──────────────────────────────────────────────────────

/// `ocr_model.OpenDataLoaderOcrModel` backed by `parser::opendataloader`.
pub struct OpenDataLoaderOcrModel {
    client: OpenDataLoaderClient,
    model: String,
}

impl std::fmt::Debug for OpenDataLoaderOcrModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenDataLoaderOcrModel")
            .field("model", &self.model)
            .finish()
    }
}

impl OpenDataLoaderOcrModel {
    pub fn from_key(key: &str, model: &str, api_base: Option<&str>) -> Result<Self> {
        let config = OpenDataLoaderConfig::from_ragflow_key(key, api_base)
            .map_err(|error| anyhow::anyhow!("[OpenDataLoader] {error}"))?;
        if config.api_url().is_empty() {
            anyhow::bail!(
                "[OpenDataLoader] opendataloader_apiserver is not configured; set OPENDATALOADER_APISERVER or pass opendataloader_apiserver in the provider key"
            );
        }
        let client = OpenDataLoaderClient::new(config)
            .map_err(|error| anyhow::anyhow!("[OpenDataLoader] {error}"))?;
        Ok(Self {
            client,
            model: model.to_string(),
        })
    }
}

#[async_trait::async_trait]
impl OcrModel for OpenDataLoaderOcrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn parse_pdf(&self, filepath: &str) -> Result<String> {
        let (file_name, data) = read_input(filepath)?;
        let output = self
            .client
            .parse_pdf(&file_name, &data, &OpenDataLoaderOptions::default())
            .await
            .map_err(|error| anyhow::anyhow!("[OpenDataLoader] {error}"))?;
        Ok(output.content)
    }
}

// ── SoMark ──────────────────────────────────────────────────────────────

/// `ocr_model.SoMarkOcrModel` backed by `parser::somark`.
pub struct SoMarkOcrModel {
    client: SoMarkClient,
    model: String,
}

impl std::fmt::Debug for SoMarkOcrModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoMarkOcrModel")
            .field("model", &self.model)
            .finish()
    }
}

impl SoMarkOcrModel {
    pub fn from_key(key: &str, model: &str, api_base: Option<&str>) -> Result<Self> {
        let config = SoMarkConfig::from_ragflow_key(key, api_base)
            .map_err(|error| anyhow::anyhow!("[SoMark] {error}"))?;
        let client = SoMarkClient::new(config)
            .map_err(|error| anyhow::anyhow!("[SoMark] {error}"))?;
        Ok(Self {
            client,
            model: model.to_string(),
        })
    }
}

#[async_trait::async_trait]
impl OcrModel for SoMarkOcrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn parse_pdf(&self, filepath: &str) -> Result<String> {
        let (file_name, data) = read_input(filepath)?;
        let output = self
            .client
            .parse_pdf(&file_name, &data, None)
            .await
            .map_err(|error| anyhow::anyhow!("[SoMark] {error}"))?;
        Ok(output.content)
    }
}

// ── Mistral OCR ─────────────────────────────────────────────────────────

/// `ocr_model.MistralOcrModel` backed by `parser::mistral_ocr`.
pub struct MistralOcrOcrModel {
    client: MistralOcrClient,
    model: String,
}

impl std::fmt::Debug for MistralOcrOcrModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MistralOcrOcrModel")
            .field("model", &self.model)
            .finish()
    }
}

impl MistralOcrOcrModel {
    /// Resolve the provider key exactly like `MistralOcrModel.__init__`:
    /// nested `{"api_key": {...}}` or a flat config, falling back to the
    /// `MISTRAL_OCR_*` environment variables; the `model` argument from the
    /// factory wins when non-empty.
    pub fn from_key(key: &str, model: &str, api_base: Option<&str>) -> Result<Self> {
        let trimmed = key.trim();
        let root: Value = if trimmed.starts_with('{') {
            serde_json::from_str(trimmed).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let empty = Value::Object(Default::default());
        let provider = match root.get("api_key") {
            Some(value) if value.is_object() => value,
            Some(_) => &root,
            None if root.is_object() => &root,
            None => &empty,
        };
        let key_as_secret = if !trimmed.is_empty() && !trimmed.starts_with('{') {
            trimmed
        } else {
            ""
        };
        let resolve = |ui: &str, upper: &str| -> Option<String> {
            provider
                .get(ui)
                .and_then(value_string)
                .or_else(|| provider.get(upper).and_then(value_string))
                .or_else(|| std::env::var(upper).ok())
                .filter(|value| !value.trim().is_empty())
        };
        let base_url = resolve("mistral_ocr_base_url", "MISTRAL_OCR_BASE_URL")
            .or_else(|| api_base.map(str::to_owned))
            .unwrap_or_else(|| "https://api.mistral.ai/v1".to_owned());
        let api_key = provider
            .get("mistral_ocr_api_key")
            .and_then(value_string)
            .or_else(|| resolve("api_key", "MISTRAL_OCR_API_KEY"))
            .or_else(|| (!key_as_secret.is_empty()).then(|| key_as_secret.to_owned()))
            .unwrap_or_default();
        if api_key.is_empty() {
            anyhow::bail!(
                "[Mistral OCR] API key is not configured; pass mistral_ocr_api_key / api_key in the provider key or set MISTRAL_OCR_API_KEY"
            );
        }
        let model_name = if !model.trim().is_empty() {
            model.trim().to_string()
        } else {
            resolve("mistral_ocr_model", "MISTRAL_OCR_MODEL")
                .unwrap_or_else(|| "mistral-ocr-latest".to_owned())
        };
        let table_format = resolve("mistral_ocr_table_format", "MISTRAL_OCR_TABLE_FORMAT")
            .unwrap_or_else(|| "html".to_owned());
        let keep_header_footer = resolve(
            "mistral_ocr_keep_header_footer",
            "MISTRAL_OCR_KEEP_HEADER_FOOTER",
        )
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
        let config = MistralOcrConfig::new(
            &base_url,
            &api_key,
            &model_name,
            &table_format,
            keep_header_footer,
        )
        .map_err(|error| anyhow::anyhow!("[Mistral OCR] {error}"))?;
        let client = MistralOcrClient::new(config)
            .map_err(|error| anyhow::anyhow!("[Mistral OCR] {error}"))?;
        Ok(Self {
            client,
            model: model_name,
        })
    }
}

#[async_trait::async_trait]
impl OcrModel for MistralOcrOcrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn parse_pdf(&self, filepath: &str) -> Result<String> {
        let (file_name, data) = read_input(filepath)?;
        let output = self
            .client
            .parse_pdf(&file_name, &data, 0, MISTRAL_MAXIMUM_PAGE_NUMBER)
            .await
            .map_err(|error| anyhow::anyhow!("[Mistral OCR] {error}"))?;
        Ok(output.content)
    }
}


