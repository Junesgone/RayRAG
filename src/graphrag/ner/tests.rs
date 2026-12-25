//! Unit tests for the local NER / POS / dependency pipeline and its merge with
//! the GraphRAG LLM extraction path.

use super::*;
use crate::graphrag::{GraphExtractionResult, KgExtractedEdge, KgExtractedNode};
use crate::graphrag_enhanced::EntityType;

const ZH_SENTENCE: &str = "马云创办了阿里巴巴，阿里巴巴总部位于杭州。";














