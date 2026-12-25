//! Local spaCy-style GraphRAG extraction pipeline.
//!
//! Mirrors upstream `rag/graphrag/ner/ner_extractor.py` (tokenize -> POS -> NER ->
//! dependency relations) and `dep_relation_extractor.py` (typed relations,
//! multi-hop inference, negation filter, confidence scoring, co-occurrence, dedup).
//! spaCy models are not bundled in the Rust build; this module provides a
//! deterministic rule/dictionary backend with explicit logging about the missing
//! model and full English/Chinese coverage (other upstream languages fall back to
//! shared relation tables and dictionary NER).

pub mod lexicon;
mod tokenizer;

pub use lexicon::*;
pub use tokenizer::{annotate_entities_pos, parse_dependencies, sentence_ranges, tokenize};

use crate::graphrag::{GraphExtractionResult, KgExtractedEdge, KgExtractedNode, clean_str};
use crate::graphrag_enhanced::EntityType;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};



/// Extracted entity — mirrors upstream `ner/types.py:Entity`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entity {
    pub text: String,
    pub label: String,
    pub start_char: usize,
    pub end_char: usize,
    pub confidence: f32,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Extracted typed relation — mirrors upstream `types.py:Relation`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Relation {
    pub subject: Entity,
    pub predicate: String,
    pub obj: Entity,
    pub confidence: f32,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Token with POS and dependency info — mirrors upstream `_build_tokens`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TokenInfo {
    pub text: String,
    pub tag: String,
    pub dep: String,
    pub head: Option<usize>,
    pub index: usize,
    pub lemma: String,
    pub pos: String,
    pub start_char: usize,
    pub end_char: usize,
}

/// Full extraction result — mirrors upstream `types.py:ExtractionResult`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExtractionResult {
    pub entities: Vec<Entity>,
    pub relations: Vec<Relation>,
    pub language: String,
    pub tokens: Vec<TokenInfo>,
    pub metadata: BTreeMap<String, String>,
}

impl Entity {
    pub fn new(text: &str, label: &str, start_char: usize, end_char: usize) -> Self {
        let mut metadata = BTreeMap::new();
        metadata.insert("source".to_string(), "local_rules".to_string());
        Self {
            text: text.to_string(),
            label: label.to_string(),
            start_char,
            end_char,
            confidence: label_confidence(label),
            metadata,
        }
    }
    /// App-level entity type (upstream `SPACY_TO_APP_ENTITY_TYPE`).
    pub fn app_type(&self) -> &'static str {
        spacy_to_app_entity_type(&self.label)
    }
}

/// Map a spaCy label to RayRAG's `EntityType` enum.
pub fn entity_type_from_label(label: &str) -> EntityType {
    match label {
        "PERSON" => EntityType::Person,
        "ORG" => EntityType::Organization,
        "GPE" | "LOC" | "FAC" => EntityType::Location,
        "DATE" | "TIME" => EntityType::Date,
        "EVENT" => EntityType::Event,
        "PRODUCT" => EntityType::Product,
        "WORK_OF_ART" | "LAW" | "LANGUAGE" | "NORP" | "MONEY" | "QUANTITY" | "PERCENT" => EntityType::Concept,
        _ => EntityType::Unknown,
    }
}

/// Whether an entity label is allowed by a configured entity-type list
/// (accepts upstream app types, server aliases like location/concept, and raw
/// label names). Empty allow-list means keep everything.
pub fn entity_label_allowed(label: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let allowed_lower: HashSet<String> = allowed.iter().map(|s| s.trim().to_lowercase()).collect();
    let app = spacy_to_app_entity_type(label);
    if allowed_lower.contains(app) || allowed_lower.contains(&label.to_lowercase()) {
        return true;
    }
    let aliases: &[&str] = match label {
        "PERSON" => &["person", "人"],
        "ORG" => &["organization", "org", "组织"],
        "GPE" | "LOC" | "FAC" => &["geo", "location", "地点"],
        "DATE" => &["event", "date", "time", "事件", "时间"],
        "TIME" => &["event", "time", "date", "事件", "时间"],
        "EVENT" => &["event", "事件"],
        "PRODUCT" => &["category", "concept", "product", "technology", "概念", "产品", "技术", "分类"],
        "WORK_OF_ART" | "LAW" | "LANGUAGE" | "NORP" | "MONEY" | "QUANTITY" | "PERCENT" => {
            &["category", "concept", "概念", "分类"]
        }
        _ => &[],
    };
    aliases.iter().any(|a| allowed_lower.contains(*a))
}

/// Context excerpt for graph descriptions (bounded by chars).
pub fn entity_context(text: &str, entity: &Entity, pad: usize) -> String {
    let raw = char_window(text, entity.start_char, entity.end_char, pad);
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = compact.chars().take(160).collect();
    if compact.chars().count() > 160 { out.push('…'); }
    out
}

static MODEL_LOGGED: AtomicBool = AtomicBool::new(false);

/// Entry point mirroring upstream `NERExtractor`.
#[derive(Debug, Clone)]
pub struct NerExtractor {
    language: &'static str,
    model_name: &'static str,
    confidence_threshold: f32,
}

impl Default for NerExtractor {
    fn default() -> Self { Self::new() }
}

impl NerExtractor {
    /// Default English extractor (upstream default `language="en"`).
    pub fn new() -> Self {
        Self { language: "en", model_name: LOCAL_MODEL_NAME, confidence_threshold: 0.3 }
    }

    /// Build for a language name/code ("Chinese", "zh", "English", ...).
    pub fn with_language(raw: &str) -> Self {
        let (language, recognized) = normalize_language(raw);
        if !recognized {
            tracing::warn!(language = %raw, "GraphRAG NER: unsupported language; falling back to English local rules");
        }
        Self { language, model_name: LOCAL_MODEL_NAME, confidence_threshold: 0.3 }
    }

    pub fn with_confidence_threshold(mut self, threshold: f32) -> Self {
        self.confidence_threshold = threshold;
        self
    }

    pub fn language(&self) -> &'static str { self.language }
    pub fn model_name(&self) -> &'static str { self.model_name }
    pub fn confidence_threshold(&self) -> f32 { self.confidence_threshold }

    /// Ensure the NLP backend is ready. spaCy models are not available in the
    /// Rust runtime, so this logs the fallback once with an explicit error-level
    /// marker (`spaCy model unavailable`) and reports the local backend.
    pub fn ensure_model(&self) {
        if !MODEL_LOGGED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                model = %self.model_name,
                language = %self.language,
                "GraphRAG NER: spaCy model unavailable (Rust build has no Python/spaCy runtime); using local rule-based POS/NER/dependency pipeline"
            );
        }
    }

    /// Run the full pipeline on one text.
    pub fn extract(&self, text: &str, extract_relations: bool, include_tokens: bool) -> ExtractionResult {
        self.ensure_model();
        let mut result = ExtractionResult { language: self.language.to_string(), ..Default::default() };
        if text.trim().is_empty() {
            tracing::debug!("GraphRAG NER: empty text skipped");
            self.fill_metadata(&mut result, 0, 0, 0);
            return result;
        }
        let mut tokens = tokenize(text, self.language);
        let n_tokens = tokens.len();
        let mut entities = extract_entities(text, &tokens, self.confidence_threshold);
        annotate_entities_pos(&mut tokens, &entities);
        parse_dependencies(text, &mut tokens, &entities, self.language);
        // enrich entities with POS/dep metadata from the covering token
        for entity in &mut entities {
            if let Some(tok) = tokens.iter().find(|t| t.start_char <= entity.start_char && t.end_char > entity.start_char) {
                entity.metadata.insert("pos".to_string(), tok.pos.clone());
                entity.metadata.insert("dep".to_string(), tok.dep.clone());
                entity.metadata.insert("tag".to_string(), tok.tag.clone());
            }
        }
        let relations = if extract_relations && entities.len() >= 2 {
            DepRelationExtractor::with_language_threshold(self.language, self.confidence_threshold)
                .extract(text, &entities, &tokens)
        } else {
            Vec::new()
        };
        let n_entities = entities.len();
        let n_relations = relations.iter().filter(|r| r.predicate != "related_to").count();
        result.entities = entities;
        result.relations = relations;
        if include_tokens { result.tokens = tokens; }
        self.fill_metadata(&mut result, n_tokens, n_entities, n_relations);
        result
    }

    /// Convenience: relations + tokens included (upstream `extract` defaults).
    pub fn extract_default(&self, text: &str) -> ExtractionResult {
        self.extract(text, true, true)
    }

    /// Batch extraction (mirrors upstream `extract_batch`).
    pub fn extract_batch(&self, texts: &[String], extract_relations: bool, include_tokens: bool) -> Vec<ExtractionResult> {
        texts.iter().map(|t| self.extract(t, extract_relations, include_tokens)).collect()
    }

    fn fill_metadata(&self, result: &mut ExtractionResult, n_tokens: usize, n_entities: usize, n_relations: usize) {
        result.metadata.insert("model".to_string(), self.model_name.to_string());
        result.metadata.insert("ner_backend".to_string(), "local_rules".to_string());
        result.metadata.insert("n_tokens".to_string(), n_tokens.to_string());
        result.metadata.insert("n_entities".to_string(), n_entities.to_string());
        result.metadata.insert("n_relations".to_string(), n_relations.to_string());
    }
}


// ── GraphRAG record conversion / merge ──────────────────────────

/// Uppercase GraphRAG record type for a spaCy label (`PERSON`,
/// `ORGANIZATION`, `LOCATION`, ...). Round-trips through
/// `graphrag_index::entity_type_from_str`.
pub fn entity_type_label(entity_type: &EntityType) -> &'static str {
    match entity_type {
        EntityType::Person => "PERSON",
        EntityType::Organization => "ORGANIZATION",
        EntityType::Location => "LOCATION",
        EntityType::Date => "DATE",
        EntityType::Technology => "TECHNOLOGY",
        EntityType::Product => "PRODUCT",
        EntityType::Event => "EVENT",
        EntityType::Concept => "CONCEPT",
        EntityType::Unknown => "UNKNOWN",
    }
}

/// Uppercase GraphRAG record type for a raw spaCy entity label.
pub fn entity_type_string(label: &str) -> &'static str {
    entity_type_label(&entity_type_from_label(label))
}

/// Sort/trim an endpoint pair so undirected graph edges compare as one key.
fn edge_pair_key(a: &str, b: &str) -> (String, String) {
    let left = clean_str(&a.trim().to_uppercase());
    let right = clean_str(&b.trim().to_uppercase());
    if left <= right { (left, right) } else { (right, left) }
}

/// Convert a local NER extraction into GraphRAG's `KgExtractedNode` /
/// `KgExtractedEdge` record shape: entity names and types are uppercased like
/// the LLM parser (`handle_single_entity_extraction`), the configured
/// entity-type allow-list is honored, descriptions carry the local context
/// window, and edges are deduplicated per undirected endpoint pair (highest
/// confidence relation wins) with sorted endpoints.
pub fn extraction_to_records(
    text: &str,
    extraction: &ExtractionResult,
    chunk_key: &str,
    entity_types: &[String],
) -> (Vec<KgExtractedNode>, Vec<KgExtractedEdge>) {
    let mut nodes: Vec<KgExtractedNode> = Vec::new();
    let mut node_names: HashSet<String> = HashSet::new();
    for entity in &extraction.entities {
        if !entity_label_allowed(&entity.label, entity_types) {
            continue;
        }
        let name = clean_str(&entity.text.to_uppercase());
        if name.is_empty() || !node_names.insert(name.clone()) {
            continue;
        }
        let mut description = clean_str(&entity_context(text, entity, 32));
        if description.is_empty() {
            description = format!("{} ({})", clean_str(&entity.text), entity.app_type());
        }
        nodes.push(KgExtractedNode {
            entity_name: name,
            entity_type: entity_type_string(&entity.label).to_string(),
            description,
            source_id: chunk_key.to_string(),
        });
    }
    // Keep the highest-confidence relation per undirected endpoint pair so
    // typed dependency relations beat generic co-occurrence.
    let mut best_by_pair: HashMap<(String, String), &Relation> = HashMap::new();
    for relation in &extraction.relations {
        let src = clean_str(&relation.subject.text.to_uppercase());
        let tgt = clean_str(&relation.obj.text.to_uppercase());
        if src.is_empty() || tgt.is_empty() || src == tgt {
            continue;
        }
        if !node_names.contains(&src) || !node_names.contains(&tgt) {
            continue;
        }
        let pair = edge_pair_key(&src, &tgt);
        match best_by_pair.get(&pair) {
            Some(existing) if existing.confidence >= relation.confidence => {}
            _ => {
                best_by_pair.insert(pair, relation);
            }
        }
    }
    let mut pairs: Vec<((String, String), &Relation)> = best_by_pair.into_iter().collect();
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let mut edges: Vec<KgExtractedEdge> = Vec::with_capacity(pairs.len());
    for ((src, tgt), relation) in pairs {
        let mut description = format!(
            "{} {} {}",
            clean_str(&relation.subject.text),
            relation.predicate,
            clean_str(&relation.obj.text)
        );
        let context = clean_str(&relation.context);
        if !context.is_empty() {
            description.push_str(": ");
            description.push_str(&context);
        }
        let weight = ((relation.confidence as f64) * 10.0).clamp(1.0, 10.0);
        edges.push(KgExtractedEdge {
            src_id: src,
            tgt_id: tgt,
            weight,
            description,
            keywords: clean_str(&relation.predicate),
            source_id: chunk_key.to_string(),
        });
    }
    (nodes, edges)
}

/// Merge local records into an existing extraction result, deduplicating
/// entities by normalized name and undirected edges by sorted endpoint pair.
/// Existing (LLM) records win conflicts and are never rewritten; only missing
/// local records are appended, and local edges whose endpoints were filtered
/// out are dropped. Returns `(added_nodes, added_edges)`.
pub fn merge_records(
    result: &mut GraphExtractionResult,
    local_nodes: Vec<KgExtractedNode>,
    local_edges: Vec<KgExtractedEdge>,
) -> (usize, usize) {
    let mut names: HashSet<String> = result
        .nodes
        .iter()
        .map(|node| clean_str(&node.entity_name.trim().to_uppercase()))
        .collect();
    let mut pairs: HashSet<(String, String)> = result
        .edges
        .iter()
        .map(|edge| edge_pair_key(&edge.src_id, &edge.tgt_id))
        .collect();
    let mut added_nodes = 0usize;
    let mut added_edges = 0usize;
    for node in local_nodes {
        let key = clean_str(&node.entity_name.trim().to_uppercase());
        if key.is_empty() || !names.insert(key) {
            continue;
        }
        result.nodes.push(node);
        added_nodes += 1;
    }
    for edge in local_edges {
        let pair = edge_pair_key(&edge.src_id, &edge.tgt_id);
        if pair.0.is_empty() || pair.1.is_empty() || pair.0 == pair.1 {
            continue;
        }
        if !names.contains(&pair.0) || !names.contains(&pair.1) {
            continue;
        }
        if !pairs.insert(pair) {
            continue;
        }
        result.edges.push(edge);
        added_edges += 1;
    }
    (added_nodes, added_edges)
}

/// Run the local NER/dependency pipeline over `text` and merge its entities and
/// relations into an existing GraphRAG extraction result (LLM or empty),
/// deduplicating against what is already present. Returns
/// `(added_nodes, added_edges)`.
pub fn merge_local_ner(
    result: &mut GraphExtractionResult,
    text: &str,
    chunk_key: &str,
    entity_types: &[String],
    language: &str,
) -> (usize, usize) {
    let extractor = NerExtractor::with_language(language);
    let extraction = extractor.extract(text, true, false);
    let (nodes, edges) = extraction_to_records(text, &extraction, chunk_key, entity_types);
    merge_records(result, nodes, edges)
}

// ── Entity extraction (local NER) ───────────────────────────────

#[derive(Debug, Clone, Copy)]
struct Candidate {
    start: usize,
    end: usize,
    label: &'static str,
    priority: u8,
    method: &'static str,
}

fn overlaps(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn token_word_starts_at(text: &str, byte_pos: usize) -> bool {
    if byte_pos >= text.len() { return false; }
    let max_chars = zh_max_word_chars().min(8);
    let chars: Vec<(usize, char)> = text[byte_pos..].char_indices().take(max_chars + 1).map(|(i, c)| (byte_pos + i, c)).collect();
    for l in (2..=chars.len()).rev() {
        let start = chars[0].0;
        let last = chars[l - 1].0;
        let end = last + chars[l - 1].1.len_utf8();
        if zh_word(&text[start..end]).is_some() { return true; }
    }
    false
}

fn is_boundary_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, ',' | '.' | ';' | ':' | '!' | '?' | '(' | ')' | '[' | ']' | '"' | '，' | '。' | '；' | '：' | '！' | '？' | '、' | '（' | '）' | '《' | '》' | '“' | '”')
}

fn collect_zh_person_candidates(text: &str, tokens: &[TokenInfo], covered: &mut Vec<(usize, usize)>) -> Vec<Candidate> {
    let mut out = Vec::new();
    let surname_set = zh_surname_set();
    let bad_chars = zh_bad_name_char_set();
    for (ti, tok) in tokens.iter().enumerate() {
        if tok.text.is_empty() || !tok.text.chars().all(is_cjk) { continue; }
        if tok.text.chars().count() != 1 { continue; }
        let start = tok.start_char;
        let chars: Vec<(usize, char)> = text[start..].char_indices().take(6).map(|(i, c)| (start + i, c)).collect();
        if chars.is_empty() || !is_cjk(chars[0].1) { continue; }
        let first = chars[0].1;
        let mut surname_len = 0usize;
        if chars.len() >= 2 {
            let two: String = chars[0..2].iter().map(|(_, c)| *c).collect();
            if zh_is_compound_surname(&two) { surname_len = 2; }
        }
        if surname_len == 0 {
            if surname_set.contains(&first) { surname_len = 1; } else { continue; }
        }
        if chars.len() <= surname_len { continue; }
        // choose the longest valid given-name length (1 or 2 chars)
        let mut chosen: Option<(usize, usize)> = None;
        for given_len in [2usize, 1usize] {
            let total = surname_len + given_len;
            if chars.len() < total { continue; }
            let mut ok = true;
            for (ci, (_, c)) in chars.iter().enumerate().take(total).skip(surname_len) {
                let _ = ci;
                if !is_cjk(*c) || bad_chars.contains(c) { ok = false; break; }
            }
            if !ok { continue; }
            if given_len == 2 {
                // do not swallow the first character of a known lexicon word
                let second_given_byte = chars[surname_len + 1].0;
                if token_word_starts_at(text, second_given_byte) { continue; }
            }
            let end = chars[total - 1].0 + chars[total - 1].1.len_utf8();
            let cand: String = chars[0..total].iter().map(|(_, c)| *c).collect();
            if zh_common_word(&cand) || bad_chars.iter().any(|bc| cand.contains(*bc)) { continue; }
            if tokens.iter().any(|t| t.text == cand && t.pos == "PROPN") { continue; }
            if covered.iter().any(|(s, e)| overlaps(start, end, *s, *e)) { continue; }
            chosen = Some((total, end));
            break;
        }
        let Some((total, end)) = chosen else { continue; };
        let cand: String = chars[0..total].iter().map(|(_, c)| *c).collect();
        // previous context
        let prev_ok = if start == 0 { true } else {
            let prev_char = text[..start].chars().next_back().unwrap_or(' ');
            let prev_tok = (0..ti).rev().find(|&k| tokens[k].end_char <= start);
            let prev_is_title = prev_tok.map(|k| zh_title_word(&tokens[k].text)).unwrap_or(false);
            is_boundary_char(prev_char)
                || "的在由是被和与及向对给让请使令有跟同于为将把从到".contains(prev_char)
                || prev_is_title
        };
        if !prev_ok { continue; }
        // next context: must be sentence boundary/punctuation or a verb/particle/prep/title
        let next_ok = if end >= text.len() { true } else {
            let next_char = text[end..].chars().next().unwrap_or(' ');
            if is_boundary_char(next_char) {
                true
            } else {
                let next_tok = tokens.iter().find(|t| t.start_char >= end);
                match next_tok {
                    None => true,
                    Some(nt) => {
                        if nt.start_char > end { true }
                        else if matches!(nt.pos.as_str(), "VERB" | "ADP" | "AUX" | "PART" | "CCONJ" | "ADV" | "SCONJ" | "PUNCT") { true }
                        else if zh_title_word(&nt.text) { true }
                        else { false }
                    }
                }
            }
        };
        if !next_ok { continue; }
        // unknown word check uses the exact token cover
        if zh_common_word(&cand) { continue; }
        covered.push((start, end));
        out.push(Candidate { start, end, label: "PERSON", priority: 70, method: "zh_person" });
    }
    out
}

fn collect_zh_org_candidates(tokens: &[TokenInfo]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        if tok.text.is_empty() || !tok.text.chars().all(is_cjk) { continue; }
        if zh_org_suffix_of(&tok.text).is_none() { continue; }
        let mut start_idx = i;
        let mut prefix_chars = 0usize;
        let mut j = i;
        while j > 0 {
            let prev = &tokens[j - 1];
            let cur = &tokens[j];
            if prev.end_char != cur.start_char { break; }
            if !prev.text.chars().all(is_cjk) { break; }
            if !matches!(prev.pos.as_str(), "NOUN" | "PROPN" | "NUM" | "ADJ") { break; }
            if zh_stop_word(&prev.text) || zh_title_word(&prev.text) { break; }
            prefix_chars += prev.text.chars().count();
            start_idx = j - 1;
            j -= 1;
            if prefix_chars >= 12 { break; }
        }
        if prefix_chars < 2 { continue; }
        out.push(Candidate {
            start: tokens[start_idx].start_char,
            end: tok.end_char,
            label: "ORG",
            priority: 85,
            method: "zh_org_suffix",
        });
    }
    out
}

fn collect_candidates(text: &str, tokens: &[TokenInfo]) -> Vec<Candidate> {
    let mut candidates: Vec<Candidate> = Vec::new();
    // English dictionary matches
    for spec in en_dict_specs() {
        for m in spec.re.find_iter(text) {
            if let Some((s, e, _)) = trimmed_span(text, m.start(), m.end()) {
                candidates.push(Candidate { start: s, end: e, label: spec.label, priority: spec.priority, method: "dict" });
            }
        }
    }
    // structural regex patterns
    for spec in regex_specs() {
        for m in spec.re.find_iter(text) {
            let raw = m.as_str();
            let label = match spec.filter {
                CandidateFilter::AcronymOrg => {
                    if en_stop_acronym(raw) { continue; }
                    "ORG"
                }
                CandidateFilter::PersonCapitalized => {
                    let words: Vec<&str> = raw.split_whitespace().collect();
                    if words.is_empty() { continue; }
                    if words.iter().any(|w| en_stop_capitalized(w) || en_org_suffix_word(w)) { continue; }
                    if words.iter().any(|w| w.chars().count() < 2) { continue; }
                    "PERSON"
                }
                CandidateFilter::WorkTitle => {
                    if raw.ends_with("法》") { "LAW" } else { "WORK_OF_ART" }
                }
                CandidateFilter::None => spec.label,
            };
            if let Some((s, e, _)) = trimmed_span(text, m.start(), m.end()) {
                candidates.push(Candidate { start: s, end: e, label, priority: spec.priority, method: "pattern" });
            }
        }
    }
    // Chinese dictionary tokens
    let mut zh_dict_count = 0usize;
    for tok in tokens {
        if let Some(word) = zh_word(&tok.text) {
            if let Some(label) = word.entity {
                candidates.push(Candidate { start: tok.start_char, end: tok.end_char, label, priority: 100, method: "dict" });
                zh_dict_count += 1;
            }
        }
    }
    let _ = zh_dict_count;
    // Chinese org suffix heuristic
    candidates.extend(collect_zh_org_candidates(tokens));
    // Chinese heuristic person names on spans not claimed by higher-level detectors
    let mut covered: Vec<(usize, usize)> = candidates.iter().map(|c| (c.start, c.end)).collect();
    let persons = collect_zh_person_candidates(text, tokens, &mut covered);
    candidates.extend(persons);
    // resolve overlaps: prefer longer spans, then higher priority, then earlier start
    candidates.sort_by(|a, b| {
        b.end.saturating_sub(b.start)
            .cmp(&a.end.saturating_sub(a.start))
            .then(b.priority.cmp(&a.priority))
            .then(a.start.cmp(&b.start))
            .then(a.label.cmp(b.label))
    });
    let mut accepted: Vec<Candidate> = Vec::new();
    for c in candidates {
        if accepted.iter().any(|a| overlaps(a.start, a.end, c.start, c.end)) { continue; }
        if SKIP_SPACY_LABELS.contains(&c.label) { continue; }
        accepted.push(c);
    }
    accepted.sort_by_key(|c| c.start);
    accepted
}

fn extract_entities(text: &str, tokens: &[TokenInfo], threshold: f32) -> Vec<Entity> {
    let candidates = collect_candidates(text, tokens);
    let mut entities = Vec::new();
    let mut seen: HashSet<(String, usize)> = HashSet::new();
    for c in candidates {
        let Some((start, end, text_value)) = trimmed_span(text, c.start, c.end) else { continue; };
        let confidence = label_confidence(c.label);
        if confidence < threshold { continue; }
        let key = (text_value.to_lowercase(), start);
        if !seen.insert(key) { continue; }
        let mut entity = Entity::new(&text_value, c.label, start, end);
        entity.confidence = confidence;
        entity.metadata.insert("method".to_string(), c.method.to_string());
        entities.push(entity);
    }
    entities.sort_by_key(|e| e.start_char);
    entities
}

// ── Dependency relation extractor ───────────────────────────────

type EntityMap = BTreeMap<String, Vec<Entity>>;

fn build_entity_map(entities: &[Entity]) -> EntityMap {
    let mut map: EntityMap = BTreeMap::new();
    for e in entities {
        let key = e.text.to_lowercase();
        map.entry(key).or_default().push(e.clone());
        let cleaned = e.text.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '。' | '，' | '；' | '：' | '！' | '？')).trim().to_lowercase();
        if !cleaned.is_empty() && cleaned != e.text.to_lowercase() {
            let entries = map.entry(cleaned).or_default();
            if !entries.iter().any(|x| x.text == e.text && x.start_char == e.start_char) {
                entries.push(e.clone());
            }
        }
    }
    map
}

fn find_best_entity<'a>(key: &str, map: &'a EntityMap, fallback_text: &str) -> Option<&'a Entity> {
    let entries = map.get(key)?;
    if entries.len() == 1 { return entries.first(); }
    entries.iter().find(|e| e.text.eq_ignore_ascii_case(fallback_text)).or_else(|| entries.first())
}

fn entity_from_subtree(token_idx: usize, tokens: &[TokenInfo], children: &[Vec<usize>], map: &EntityMap, text: &str) -> Option<Entity> {
    if token_idx >= tokens.len() { return None; }
    let mut min_char = tokens[token_idx].start_char;
    let mut max_char = tokens[token_idx].end_char;
    let mut stack = vec![token_idx];
    let mut seen = HashSet::new();
    while let Some(idx) = stack.pop() {
        if !seen.insert(idx) { continue; }
        let tok = &tokens[idx];
        if !matches!(tok.dep.as_str(), "prep" | "punct" | "det" | "aux" | "auxpass" | "cc" | "conj") {
            if tok.start_char < min_char { min_char = tok.start_char; }
            if tok.end_char > max_char { max_char = tok.end_char; }
        }
        for &child in &children[idx] {
            stack.push(child);
        }
    }
    if min_char >= max_char || max_char > text.len() { return None; }
    let key = text[min_char..max_char].trim().to_lowercase();
    if key.is_empty() { return None; }
    if let Some(ent) = find_best_entity(&key, map, &key) { return Some(ent.clone()); }
    for sep in [" and ", " or ", ", ", "、", "和", "与", "及", "以及"] {
        if let Some(pos) = key.find(sep) {
            let first = key[..pos].trim();
            if let Some(ent) = find_best_entity(first, map, first) { return Some(ent.clone()); }
        }
    }
    // deterministic longest substring fallback (mirrors upstream `ek in key or key in ek`)
    let mut best: Option<(&String, &Vec<Entity>)> = None;
    for (ek, ev) in map {
        if ek.chars().count() < 2 { continue; }
        if key.contains(ek.as_str()) || ek.contains(key.as_str()) {
            let better = best.map(|(bk, _)| ek.chars().count() > bk.chars().count()).unwrap_or(true);
            if better { best = Some((ek, ev)); }
        }
    }
    best.and_then(|(_, ev)| ev.first().cloned())
}

fn children_map(tokens: &[TokenInfo]) -> Vec<Vec<usize>> {
    let mut children = vec![Vec::new(); tokens.len()];
    for (i, t) in tokens.iter().enumerate() {
        if let Some(head) = t.head {
            if head < tokens.len() && head != i {
                children[head].push(i);
            }
        }
    }
    children
}

fn role_entities(
    verb: usize,
    role: &str,
    tokens: &[TokenInfo],
    children: &[Vec<usize>],
    map: &EntityMap,
    text: &str,
) -> Vec<(Entity, Option<String>)> {
    if verb >= tokens.len() { return Vec::new(); }
    let mut out = Vec::new();
    for &child in &children[verb] {
        match role {
            "subj" if tokens[child].dep == "nsubj" => {
                if let Some(e) = entity_from_subtree(child, tokens, children, map, text) { out.push((e, None)); }
            }
            "pass_subj" if tokens[child].dep == "nsubjpass" => {
                if let Some(e) = entity_from_subtree(child, tokens, children, map, text) { out.push((e, None)); }
            }
            "dobj" if tokens[child].dep == "dobj" => {
                if let Some(e) = entity_from_subtree(child, tokens, children, map, text) { out.push((e, None)); }
            }
            "agent" if tokens[child].dep == "agent" => {
                let mut found = None;
                for &gc in &children[child] {
                    if tokens[gc].dep == "pobj" {
                        found = entity_from_subtree(gc, tokens, children, map, text);
                        if found.is_some() { break; }
                    }
                }
                if found.is_none() && tokens[child].pos != "ADP" {
                    found = entity_from_subtree(child, tokens, children, map, text);
                }
                if let Some(e) = found { out.push((e, None)); }
            }
            "prep_obj" if tokens[child].dep == "prep" => {
                let prep = if tokens[child].lemma.is_empty() { tokens[child].text.to_lowercase() } else { tokens[child].lemma.to_lowercase() };
                let mut found = None;
                for &gc in &children[child] {
                    if tokens[gc].dep == "pobj" {
                        found = entity_from_subtree(gc, tokens, children, map, text);
                        if found.is_some() { break; }
                    }
                }
                if found.is_none() {
                    for &gc in &children[child] {
                        if tokens[gc].dep == "pobj" { continue; }
                        let candidate = entity_from_subtree(gc, tokens, children, map, text);
                        if candidate.is_some() { found = candidate; break; }
                    }
                }
                if let Some(e) = found { out.push((e, Some(prep))); }
            }
            _ => {}
        }
    }
    out
}

fn first_entity(list: Vec<(Entity, Option<String>)>) -> Option<Entity> {
    list.into_iter().next().map(|(e, _)| e)
}

fn inherited_subject(
    verb: usize,
    tokens: &[TokenInfo],
    children: &[Vec<usize>],
    map: &EntityMap,
    text: &str,
    depth: usize,
) -> Option<Entity> {
    if depth > 4 { return None; }
    if tokens[verb].dep != "conj" { return None; }
    let head = tokens[verb].head?;
    for role in ["pass_subj", "subj"] {
        if let Some(e) = first_entity(role_entities(head, role, tokens, children, map, text)) {
            return Some(e);
        }
    }
    inherited_subject(head, tokens, children, map, text, depth + 1)
}

fn verb_is_passive(verb: usize, tokens: &[TokenInfo], children: &[Vec<usize>], language: &str) -> bool {
    let has_aux = children[verb].iter().any(|&c| tokens[c].pos == "AUX" || matches!(tokens[c].dep.as_str(), "aux" | "auxpass"));
    let has_agent = children[verb].iter().any(|&c| tokens[c].dep == "agent");
    let aux_be = children[verb].iter().any(|&c| tokens[c].pos == "AUX" && (is_be_lemma(&tokens[c].lemma, language) || matches!(tokens[c].text.to_lowercase().as_str(), "was" | "were" | "is" | "are" | "been" | "be")));
    let ends_ed = tokens[verb].text.to_lowercase().ends_with("ed") || matches!(tokens[verb].lemma.as_str(), "bear" | "write" | "make" | "build" | "sell" | "lead" | "run" | "set");
    ((language == "zh" || language == "ja") && has_agent) || (aux_be && (ends_ed || has_agent)) || (has_aux && has_agent)
}

fn make_relation(subject: &Entity, predicate: &str, obj: &Entity, confidence: f32, method: &str, verb: &str, prep: Option<&str>, context: &str) -> Relation {
    let mut metadata = BTreeMap::new();
    metadata.insert("method".to_string(), method.to_string());
    metadata.insert("verb".to_string(), verb.to_string());
    if let Some(prep) = prep { if !prep.is_empty() { metadata.insert("prep".to_string(), prep.to_string()); } }
    Relation {
        subject: subject.clone(),
        predicate: predicate.to_string(),
        obj: obj.clone(),
        confidence,
        context: context.to_string(),
        metadata,
    }
}

/// Dependency-based typed relation extractor — mirrors upstream
/// `DepRelationExtractor` (roles, passive/active, copula, multi-hop, negation,
/// confidence, co-occurrence, dedup) plus local coordination / appositive /
/// modifier rules.
#[derive(Debug, Clone)]
pub struct DepRelationExtractor {
    pub language: &'static str,
    pub confidence_threshold: f32,
    pub max_distance: usize,
}

impl Default for DepRelationExtractor {
    fn default() -> Self { Self::with_language("en") }
}

impl DepRelationExtractor {
    pub fn with_language(raw: &str) -> Self {
        let (language, _) = normalize_language(raw);
        Self { language, confidence_threshold: 0.3, max_distance: 100 }
    }

    pub fn with_language_threshold(raw: &str, threshold: f32) -> Self {
        let mut ex = Self::with_language(raw);
        ex.confidence_threshold = threshold;
        ex
    }

    /// Extract relations from pre-tokenized text (upstream `extract`).
    pub fn extract(&self, text: &str, entities: &[Entity], tokens: &[TokenInfo]) -> Vec<Relation> {
        if entities.len() < 2 || tokens.is_empty() { return Vec::new(); }
        let map = build_entity_map(entities);
        let children = children_map(tokens);
        let mut relations = self.extract_with_dep(text, entities, tokens, &children, &map);
        relations.extend(self.extract_appositives(text, tokens, entities));
        relations.extend(self.extract_coordination(text, entities));
        relations.extend(self.extract_modifiers(tokens, &children, &map, text));
        relations.extend(self.extract_cooccurrence(text, entities, tokens));
        relations = Self::infer_multi_hop(relations);
        relations = Self::deduplicate(relations);
        relations.into_iter().filter(|r| r.confidence >= self.confidence_threshold).collect()
    }

    fn extract_with_dep(&self, text: &str, _entities: &[Entity], tokens: &[TokenInfo], children: &[Vec<usize>], map: &EntityMap) -> Vec<Relation> {
        let mut relations = Vec::new();
        for idx in 0..tokens.len() {
            let dep = tokens[idx].dep.as_str();
            let is_root = dep == "ROOT";
            let is_conj_verb = dep == "conj" && (tokens[idx].pos == "VERB" || tokens[idx].pos == "AUX")
                && tokens[idx].head.is_some_and(|h| tokens[h].pos == "VERB" || tokens[h].pos == "AUX");
            if !is_root && !is_conj_verb { continue; }
            let negation = children[idx].iter().any(|&c| tokens[c].dep == "neg");
            if negation { continue; }
            let mut nsubj = first_entity(role_entities(idx, "subj", tokens, children, map, text));
            let mut nsubjpass = first_entity(role_entities(idx, "pass_subj", tokens, children, map, text));
            let dobj = first_entity(role_entities(idx, "dobj", tokens, children, map, text));
            let agent = first_entity(role_entities(idx, "agent", tokens, children, map, text));
            let prep_list = role_entities(idx, "prep_obj", tokens, children, map, text);
            if nsubj.is_none() && nsubjpass.is_none() && dep == "conj" {
                if let Some(inherited) = inherited_subject(idx, tokens, children, map, text, 0) {
                    if verb_is_passive(idx, tokens, children, self.language) {
                        nsubjpass = Some(inherited);
                    } else {
                        nsubj = Some(inherited);
                    }
                }
            }
            let verb_lemma = if tokens[idx].lemma.is_empty() { tokens[idx].text.to_lowercase() } else { tokens[idx].lemma.to_lowercase() };
            let has_aux = children[idx].iter().any(|&c| tokens[c].pos == "AUX" || matches!(tokens[c].dep.as_str(), "aux" | "auxpass"));
            let aux_be = children[idx].iter().any(|&c| tokens[c].pos == "AUX" && (is_be_lemma(&tokens[c].lemma, self.language) || matches!(tokens[c].text.to_lowercase().as_str(), "was" | "were" | "is" | "are" | "been" | "be")));
            let ends_ed = tokens[idx].text.to_lowercase().ends_with("ed") || matches!(verb_lemma.as_str(), "bear" | "write" | "make" | "build" | "sell" | "lead" | "run" | "set");
            let is_passive_candidate = agent.is_some() && (has_aux || self.language == "zh" || self.language == "ja");
            let passive_like = aux_be && (ends_ed || agent.is_some() || !prep_list.is_empty());
            let effective_nsubjpass = nsubjpass.clone().or_else(|| {
                if is_passive_candidate || passive_like { nsubj.clone() } else { None }
            });
            let effective_nsubj = if effective_nsubjpass.is_some() { None } else { nsubj };
            // passive: X was founded/acquired by Y
            if let (Some(subj_pass), Some(agent_e)) = (effective_nsubjpass.as_ref(), agent.as_ref()) {
                let mut prep = String::new();
                for candidate in passive_prep_candidates() {
                    if verb_relation(&verb_lemma, Some(candidate)).is_some() {
                        prep = candidate.to_string();
                        break;
                    }
                }
                if !prep.is_empty() {
                    if let Some(rel_type) = verb_relation(&verb_lemma, Some(&prep)) {
                        let (s, o) = if rel_type == "founded_by" || rel_type == "acquired" {
                            (subj_pass, agent_e)
                        } else {
                            (agent_e, subj_pass)
                        };
                        relations.push(make_relation(s, rel_type, o, 0.90, "passive", &verb_lemma, Some(&prep), ""));
                    }
                }
            }
            // active: X VERB Y or X VERB prep Y
            if let Some(subj_e) = effective_nsubj.as_ref() {
                if let Some(dobj_e) = dobj.as_ref() {
                    let ruled = verb_relation(&verb_lemma, None).map(|r| (r.to_string(), false))
                        .or_else(|| active_verb_relation(&verb_lemma).map(|(r, reverse)| (r.to_string(), reverse)));
                    if let Some((pred, reverse)) = ruled {
                        let (s, o) = if reverse { (dobj_e, subj_e) } else { (subj_e, dobj_e) };
                        relations.push(make_relation(s, &pred, o, 0.85, if verb_relation(&verb_lemma, None).is_some() { "active" } else { "active_svo" }, &verb_lemma, None, ""));
                    }
                }
                for (prep_e, prep_l) in &prep_list {
                    if let Some(prep) = prep_l.as_deref() {
                        if let Some(rel_type) = verb_relation(&verb_lemma, Some(prep)) {
                            relations.push(make_relation(subj_e, rel_type, prep_e, 0.85, "active_prep", &verb_lemma, Some(prep), ""));
                        }
                    }
                }
            }
            // passive with prep: X is based in Y
            if let Some(subj_pass) = effective_nsubjpass.as_ref() {
                if agent.is_none() && !prep_list.is_empty() {
                    for (prep_e, prep_l) in &prep_list {
                        if let Some(prep) = prep_l.as_deref() {
                            let rel_type = verb_relation(&verb_lemma, Some(prep))
                                .or_else(|| verb_relation(&format!("be+{verb_lemma}"), Some(prep)));
                            if let Some(rel_type) = rel_type {
                                relations.push(make_relation(subj_pass, rel_type, prep_e, 0.85, "passive_prep", &verb_lemma, Some(prep), ""));
                            }
                        }
                    }
                }
            }
            if verb_lemma == "be" || (self.language == "zh" && verb_lemma == "是") {
                relations.extend(self.extract_copula(text, idx, tokens, children, map));
            }
        }
        relations
    }

    fn extract_copula(&self, text: &str, root: usize, tokens: &[TokenInfo], children: &[Vec<usize>], map: &EntityMap) -> Vec<Relation> {
        let mut relations = Vec::new();
        let Some(subj) = first_entity(role_entities(root, "subj", tokens, children, map, text)) else { return relations; };
        let mut title_lemma: Option<String> = None;
        let mut prep_obj: Option<Entity> = None;
        for &c in &children[root] {
            if !matches!(tokens[c].dep.as_str(), "attr" | "pred") { continue; }
            for &cc in &children[c] {
                if !matches!(tokens[cc].dep.as_str(), "prep" | "mo" | "case") { continue; }
                for &gc in &children[cc] {
                    if let Some(obj) = entity_from_subtree(gc, tokens, children, map, text) {
                        let lemma = if tokens[c].lemma.is_empty() { tokens[c].text.to_lowercase() } else { tokens[c].lemma.to_lowercase() };
                        title_lemma = Some(lemma);
                        prep_obj = Some(obj);
                        break;
                    }
                }
                if prep_obj.is_some() { break; }
            }
            if prep_obj.is_some() { break; }
        }
        let (Some(title), Some(obj)) = (title_lemma, prep_obj) else { return relations; };
        if let Some(rel_types) = copula_title_relations(&title) {
            for rt in rel_types {
                let mut rel = Relation {
                    subject: subj.clone(),
                    predicate: (*rt).to_string(),
                    obj: obj.clone(),
                    confidence: 0.88,
                    context: text.to_string(),
                    metadata: BTreeMap::new(),
                };
                rel.metadata.insert("method".to_string(), "copula".to_string());
                rel.metadata.insert("title".to_string(), title.clone());
                relations.push(rel);
            }
        }
        relations
    }

    fn extract_appositives(&self, text: &str, tokens: &[TokenInfo], entities: &[Entity]) -> Vec<Relation> {
        let mut relations = Vec::new();
        if entities.len() < 2 { return relations; }
        for (i, tok) in tokens.iter().enumerate() {
            if tok.pos == "PUNCT" || tok.pos == "VERB" { continue; }
            if inside_entity(entities, tok.start_char) { continue; }
            let Some(rel_types) = copula_title_relations(&tok.text) else { continue; };
            let prev_entity = entities.iter().filter(|e| e.end_char <= tok.start_char).max_by_key(|e| e.end_char);
            let next_entity = entities.iter().filter(|e| e.start_char >= tok.end_char).min_by_key(|e| e.start_char);
            // Pattern A: Org TITLE Person  (Apple CEO Tim Cook)
            if let (Some(org), Some(person)) = (prev_entity, next_entity) {
                let gap_before = text[org.end_char..tok.start_char].chars().count();
                let gap_after = text[tok.end_char..person.start_char].chars().count();
                if gap_before <= 3 && gap_after <= 3 && matches!(org.label.as_str(), "ORG" | "GPE" | "FAC") && person.label == "PERSON" {
                    relations.extend(self.title_relations(text, person, org, rel_types, &tok.text, "appos"));
                    continue;
                }
            }
            // Pattern B: Person TITLE of/at/的/在 Org  (Tim Cook, CEO of Apple)
            if let (Some(person), Some(org)) = (prev_entity, next_entity) {
                let gap_before = text[person.end_char..tok.start_char].chars().count();
                let gap_after = text[tok.end_char..org.start_char].chars().count();
                let between = &text[tok.end_char..org.start_char];
                let between_ok = between.trim_start().starts_with("of") || between.trim_start().starts_with("at") || between.trim_start().starts_with("的") || between.trim_start().starts_with("在") || between.trim().is_empty();
                if gap_before <= 3 && gap_after <= 8 && between_ok && person.label == "PERSON" && matches!(org.label.as_str(), "ORG" | "GPE" | "FAC") {
                    relations.extend(self.title_relations(text, person, org, rel_types, &tok.text, "appos"));
                }
            }
            let _ = i;
        }
        relations
    }

    fn title_relations(&self, _text: &str, person: &Entity, org: &Entity, rel_types: &[&str], title: &str, method: &str) -> Vec<Relation> {
        let mut out = Vec::new();
        for rt in rel_types {
            let mut rel = Relation {
                subject: person.clone(),
                predicate: (*rt).to_string(),
                obj: org.clone(),
                confidence: 0.88,
                context: String::new(),
                metadata: BTreeMap::new(),
            };
            rel.metadata.insert("method".to_string(), method.to_string());
            rel.metadata.insert("title".to_string(), title.to_lowercase());
            out.push(rel);
        }
        out
    }

    fn extract_coordination(&self, text: &str, entities: &[Entity]) -> Vec<Relation> {
        let mut relations = Vec::new();
        if entities.len() < 2 { return relations; }
        let mut sorted: Vec<&Entity> = entities.iter().collect();
        sorted.sort_by_key(|e| e.start_char);
        for pair in sorted.windows(2) {
            let e1 = pair[0];
            let e2 = pair[1];
            if e1.end_char > e2.start_char { continue; }
            let gap = &text[e1.end_char..e2.start_char];
            if gap.chars().count() > 16 { continue; }
            if is_coordination_gap(gap) {
                let mut rel = Relation {
                    subject: e1.clone(),
                    predicate: "conj".to_string(),
                    obj: e2.clone(),
                    confidence: 0.6,
                    context: char_window(text, e1.start_char, e2.end_char, 20),
                    metadata: BTreeMap::new(),
                };
                rel.metadata.insert("method".to_string(), "coordination".to_string());
                relations.push(rel);
            }
        }
        relations
    }

    fn extract_modifiers(&self, tokens: &[TokenInfo], children: &[Vec<usize>], map: &EntityMap, text: &str) -> Vec<Relation> {
        let mut relations = Vec::new();
        for (i, tok) in tokens.iter().enumerate() {
            if !matches!(tok.dep.as_str(), "amod" | "compound" | "poss") { continue; }
            let Some(head) = tok.head else { continue; };
            if head >= tokens.len() { continue; }
            let mod_ent = entity_from_subtree(i, tokens, children, map, text);
            let head_ent = entity_from_subtree(head, tokens, children, map, text);
            if let (Some(m), Some(h)) = (mod_ent, head_ent) {
                if m.text.to_lowercase() == h.text.to_lowercase() { continue; }
                let mut rel = Relation {
                    subject: m,
                    predicate: "modifies".to_string(),
                    obj: h,
                    confidence: 0.55,
                    context: String::new(),
                    metadata: BTreeMap::new(),
                };
                rel.metadata.insert("method".to_string(), "modifier".to_string());
                rel.metadata.insert("dep".to_string(), tok.dep.clone());
                relations.push(rel);
            }
        }
        relations
    }

    fn extract_cooccurrence(&self, text: &str, entities: &[Entity], tokens: &[TokenInfo]) -> Vec<Relation> {
        if entities.len() < 2 { return Vec::new(); }
        let sentence_ranges = sentence_ranges(text, tokens, entities);
        let same_sent = |a: usize, b: usize| -> bool {
            sentence_ranges.iter().any(|&(s, e)| a >= s && a < e && b >= s && b < e)
        };
        let mut rels = Vec::new();
        for i in 0..entities.len() {
            for j in i + 1..entities.len() {
                let e1 = &entities[i];
                let e2 = &entities[j];
                if !same_sent(e1.start_char, e2.start_char) { continue; }
                let (left, right) = if e1.start_char <= e2.start_char { (e1, e2) } else { (e2, e1) };
                if left.end_char > right.start_char { continue; }
                if text[left.end_char..right.start_char].chars().count() > self.max_distance { continue; }
                let mut rel = Relation {
                    subject: e1.clone(),
                    predicate: "related_to".to_string(),
                    obj: e2.clone(),
                    confidence: 0.4,
                    context: char_window(text, e1.start_char.min(e2.start_char), e1.end_char.max(e2.end_char), 20),
                    metadata: BTreeMap::new(),
                };
                rel.metadata.insert("method".to_string(), "cooccurrence".to_string());
                rels.push(rel);
            }
        }
        rels
    }

    /// Multi-hop inference: A rel1 B and B rel2 C => A rel3 C.
    pub fn infer_multi_hop(relations: Vec<Relation>) -> Vec<Relation> {
        let mut by_subj: HashMap<String, Vec<Relation>> = HashMap::new();
        for r in &relations {
            if r.predicate == "related_to" { continue; }
            by_subj.entry(r.subject.text.to_lowercase()).or_default().push(r.clone());
        }
        let mut inferred = Vec::new();
        for r in &relations {
            if r.predicate == "related_to" { continue; }
            let obj_key = r.obj.text.to_lowercase();
            if let Some(next_rels) = by_subj.get(&obj_key) {
                for r2 in next_rels {
                    if let Some(inferred_rel) = multi_hop(&r.predicate, &r2.predicate) {
                        let mut rel = Relation {
                            subject: r.subject.clone(),
                            predicate: inferred_rel.to_string(),
                            obj: r2.obj.clone(),
                            confidence: r.confidence.min(r2.confidence) * 0.9,
                            context: String::new(),
                            metadata: BTreeMap::new(),
                        };
                        rel.metadata.insert("method".to_string(), "multi_hop".to_string());
                        rel.metadata.insert("via".to_string(), format!("{}→{}", r.predicate, r2.predicate));
                        inferred.push(rel);
                    }
                }
            }
        }
        let mut out = relations;
        out.extend(inferred);
        out
    }

    /// Deduplicate relations, treating reversed endpoint pairs as duplicates.
    pub fn deduplicate(relations: Vec<Relation>) -> Vec<Relation> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in relations {
            let sk = r.subject.text.to_lowercase();
            let ok = r.obj.text.to_lowercase();
            let key = (sk.clone(), r.predicate.clone(), ok.clone());
            let rev = (ok, r.predicate.clone(), sk);
            if seen.contains(&key) || seen.contains(&rev) { continue; }
            seen.insert(key);
            out.push(r);
        }
        out
    }
}

fn inside_entity(entities: &[Entity], pos: usize) -> bool {
    entities.iter().any(|e| pos >= e.start_char && pos < e.end_char)
}
