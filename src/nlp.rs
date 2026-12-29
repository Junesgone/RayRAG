//! NLP module — BM25 keyword scoring, synonym expansion, query rewriting.
//! Replaces RAGFlow's `rag/nlp/query.py` + `term_weight.py` + `synonym.py`.

use std::collections::HashMap;

// ── BM25 Scorer ─────────────────────────────────────────────────

/// BM25 scoring for keyword-based search (hybrid with vector).
pub struct Bm25Scorer {
    /// k1 parameter (term frequency saturation)
    k1: f32,
    /// b parameter (length normalization)
    b: f32,
    /// Average document length
    avg_dl: f32,
    /// Document count
    doc_count: usize,
    /// Term → document frequency
    term_doc_freq: HashMap<String, usize>,
}

impl Bm25Scorer {
    pub fn new() -> Self {
        Self {
            k1: 1.2,
            b: 0.75,
            avg_dl: 100.0,
            doc_count: 0,
            term_doc_freq: HashMap::new(),
        }
    }

    /// Index a set of documents.
    pub fn index(&mut self, documents: &[&str]) {
        self.doc_count = documents.len();
        let mut total_len = 0;
        for doc in documents {
            total_len += Self::word_count(doc);
            let mut seen = std::collections::HashSet::new();
            for word in tokenize(doc) {
                if seen.insert(word.clone()) {
                    *self.term_doc_freq.entry(word.clone()).or_insert(0) += 1;
                }
            }
        }
        if self.doc_count > 0 {
            self.avg_dl = total_len as f32 / self.doc_count as f32;
        }
    }

    /// Compute BM25 score for a query against a document.
    pub fn score(&self, query: &str, doc: &str) -> f32 {
        let doc_len = Self::word_count(doc) as f32;
        let query_terms = tokenize(query);
        if query_terms.is_empty() || self.doc_count == 0 {
            return 0.0;
        }

        let mut score = 0.0;
        for term in &query_terms {
            let df = *self.term_doc_freq.get(term).unwrap_or(&0) as f32;
            if df == 0.0 {
                continue;
            }
            // IDF component
            let idf = ((self.doc_count as f32 - df + 0.5) / (df + 0.5) + 1.0)
                .ln()
                .max(0.0);
            // TF component
            let tf = term_frequency(doc, term);
            let numerator = tf * (self.k1 + 1.0);
            let denominator = tf + self.k1 * (1.0 - self.b + self.b * doc_len / self.avg_dl);
            score += idf * numerator / denominator;
        }
        score
    }

    /// Weighted BM25 score: per-term query weights (RAGFlow term_weight.py)
    /// scale each term's contribution before summation. Tokens absent from
    /// the weight map keep weight 1.0.
    pub fn score_weighted(&self, query: &str, doc: &str, weights: &[(&str, f64)]) -> f32 {
        let doc_len = Self::word_count(doc) as f32;
        let query_terms = tokenize(query);
        if query_terms.is_empty() || self.doc_count == 0 {
            return 0.0;
        }
        let weight_of = |term: &str| -> f32 {
            weights
                .iter()
                .find(|(t, _)| *t == term)
                .map(|(_, w)| *w as f32)
                .unwrap_or(1.0)
        };
        let mut score = 0.0;
        for term in &query_terms {
            let df = *self.term_doc_freq.get(term).unwrap_or(&0) as f32;
            if df == 0.0 {
                continue;
            }
            let idf = ((self.doc_count as f32 - df + 0.5) / (df + 0.5) + 1.0)
                .ln()
                .max(0.0);
            let tf = term_frequency(doc, term);
            let numerator = tf * (self.k1 + 1.0);
            let denominator = tf + self.k1 * (1.0 - self.b + self.b * doc_len / self.avg_dl);
            score += weight_of(term) * idf * numerator / denominator;
        }
        score
    }

    /// Hybrid search: combine BM25 score with vector similarity score.
    pub fn hybrid_score(&self, query: &str, doc: &str, vector_score: f32, bm25_weight: f32) -> f32 {
        let bm25 = self.score(query, doc);
        // Normalize BM25 to 0-1 range (approximate)
        let bm25_norm = (bm25 / (bm25 + 5.0)).min(1.0);
        bm25_weight * bm25_norm + (1.0 - bm25_weight) * vector_score
    }

    fn word_count(text: &str) -> usize {
        tokenize(text).len()
    }
}

impl Default for Bm25Scorer {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute term frequency in a document (normalized).
fn term_frequency(doc: &str, term: &str) -> f32 {
    let words = tokenize(doc);
    if words.is_empty() {
        return 0.0;
    }
    let count = words.iter().filter(|w| w.as_str() == term).count();
    count as f32 / words.len() as f32
}

/// Tokenize text into lowercase words (alphanumeric only).
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut alphanumeric = String::new();
    let mut cjk_run = Vec::new();

    let flush_alphanumeric = |buffer: &mut String, output: &mut Vec<String>| {
        if !buffer.is_empty() && !is_stop_word(buffer) {
            output.push(std::mem::take(buffer));
        } else {
            buffer.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, output: &mut Vec<String>| {
        output.extend(run.iter().map(char::to_string));
        output.extend(run.windows(2).map(|pair| pair.iter().collect()));
        run.clear();
    };

    for ch in text.to_lowercase().chars() {
        if is_cjk(ch) {
            flush_alphanumeric(&mut alphanumeric, &mut tokens);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut tokens);
            alphanumeric.push(ch);
        } else {
            flush_alphanumeric(&mut alphanumeric, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    flush_alphanumeric(&mut alphanumeric, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);
    tokens
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

fn is_stop_word(w: &str) -> bool {
    matches!(
        w,
        "the"
            | "and"
            | "for"
            | "with"
            | "this"
            | "that"
            | "are"
            | "was"
            | "were"
            | "been"
            | "have"
            | "has"
            | "had"
            | "not"
            | "but"
            | "from"
            | "they"
            | "will"
            | "would"
            | "could"
            | "should"
            | "can"
            | "may"
            | "might"
            | "shall"
            | "its"
            | "his"
            | "her"
            | "our"
            | "your"
            | "their"
            | "them"
    )
}

// ── Synonym Expansion ───────────────────────────────────────────

/// Synonym dictionary for query expansion.
pub struct SynonymDict {
    /// Term → list of synonyms
    synonyms: HashMap<String, Vec<String>>,
}

impl SynonymDict {
    pub fn new() -> Self {
        let mut synonyms = HashMap::new();
        // Common synonym pairs
        let pairs = vec![
            ("fast", vec!["quick", "rapid", "speedy"]),
            ("slow", vec!["sluggish", "lethargic"]),
            ("big", vec!["large", "huge", "enormous"]),
            ("small", vec!["tiny", "little", "miniature"]),
            ("good", vec!["great", "excellent", "fine"]),
            ("bad", vec!["poor", "terrible", "awful"]),
            ("create", vec!["make", "build", "construct"]),
            ("error", vec!["mistake", "fault", "bug"]),
            ("help", vec!["assist", "support", "aid"]),
            ("start", vec!["begin", "initiate", "commence"]),
            ("stop", vec!["halt", "cease", "terminate"]),
            ("use", vec!["utilize", "employ", "apply"]),
            ("show", vec!["display", "exhibit", "reveal"]),
            ("find", vec!["discover", "locate", "detect"]),
            ("change", vec!["modify", "alter", "transform"]),
        ];
        for (k, v) in pairs {
            synonyms.insert(k.to_string(), v.iter().map(|s| s.to_string()).collect());
            for s in &v.iter().map(|s| s.to_string()).collect::<Vec<_>>() {
                let mut entry: Vec<String> = vec![k.to_string()];
                entry.extend(v.iter().filter(|&&x| x != s).map(|s| s.to_string()));
                synonyms.insert(s.clone(), entry);
            }
        }
        Self { synonyms }
    }

    /// Build a dictionary from a synonym.json-style map (key → string or
    /// list of strings). Keys are lowercased, mirroring RAGFlow Dealer's
    /// `{k.lower(): v}` normalization. Mirrors the custom-dictionary half of
    /// `synonym.py Dealer.lookup`.
    pub fn from_json_map(map: &serde_json::Map<String, serde_json::Value>) -> Self {
        let mut synonyms = HashMap::new();
        for (k, v) in map {
            let key = k.to_lowercase();
            let entry = match v {
                serde_json::Value::String(s) => vec![s.clone()],
                serde_json::Value::Array(items) => items
                    .iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect(),
                _ => continue,
            };
            if !entry.is_empty() {
                synonyms.insert(key, entry);
            }
        }
        Self { synonyms }
    }

    /// Look up synonyms for a token, mirroring RAGFlow `synonym.py
    /// Dealer.lookup`: normalized whitespace, custom dictionary first, then
    /// a WordNet-equivalent fallback for pure-alpha tokens (built-in table
    /// replaces NLTK wordnet to stay dependency-free and offline-friendly).
    /// Returns at most `topn` entries.
    pub fn lookup(&self, tk: &str, topn: usize) -> Vec<String> {
        if tk.is_empty() {
            return Vec::new();
        }
        let key = tk.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(res) = self.synonyms.get(&key) {
            return res.iter().take(topn).cloned().collect();
        }
        // WordNet-equivalent fallback for pure lowercase alpha tokens
        if key.chars().all(|c| c.is_ascii_lowercase())
            && let Some(res) = self.synonyms.get(&key)
        {
            return res.iter().take(topn).cloned().collect();
        }
        Vec::new()
    }

    /// Expand a query with synonyms (limit to top N expansions).
    pub fn expand(&self, query: &str, max_expansions: usize) -> String {
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut expanded = String::new();
        let mut added = 0;

        for word in &words {
            expanded.push_str(word);
            expanded.push(' ');

            let lower = word
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            if let Some(syns) = self.synonyms.get(&lower) {
                for syn in syns.iter().take(2) {
                    if added >= max_expansions {
                        break;
                    }
                    expanded.push_str(syn);
                    expanded.push(' ');
                    added += 1;
                }
            }
        }

        expanded.trim().to_string()
    }
}

impl Default for SynonymDict {
    fn default() -> Self {
        Self::new()
    }
}

// ── Term Weight Computer ────────────────────────────────────────
// Mirrors RAGFlow `rag/nlp/term_weight.py` Dealer class: per-term query
// weights = (0.3*idf(freq) + 0.7*idf(df)) * ner(t), normalized.
// Uses this module's tokenizer instead of jieba; resource files (ner.json /
// term.freq) are optional and degrade to defaults when absent.

/// Term weight computer — RAGFlow `Dealer` port.
pub struct TermWeightComputer {
    /// Chinese/query stop words (RAGFlow Dealer.stop_words verbatim).
    stop_words: std::collections::HashSet<String>,
    /// NER category table (ner.json): term -> category.
    ne: HashMap<String, String>,
    /// Document frequency table (term.freq): term -> df.
    df: HashMap<String, f64>,
}

impl TermWeightComputer {
    pub fn new() -> Self {
        let stop_words = [
            "请问", "您", "你", "我", "他", "是", "的", "就", "有", "于", "及", "即", "在", "为",
            "最", "有", "从", "以", "了", "将", "与", "吗", "吧", "中", "#", "什么", "怎么",
            "哪个", "哪些", "啥", "相关",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        Self {
            stop_words,
            ne: HashMap::new(),
            df: HashMap::new(),
        }
    }

    /// Attach NER + document-frequency resource tables (from ner.json /
    /// term.freq when available). Degrades gracefully when absent.
    pub fn with_resources(mut self, ne: HashMap<String, String>, df: HashMap<String, f64>) -> Self {
        self.ne = ne;
        self.df = df;
        self
    }

    /// Pre-tokenize: split, drop stop words, drop bare single digits when
    /// `num` is false, and replace punctuation-class tokens with "#" which
    /// are then dropped (mirrors Dealer.pretoken).
    pub fn pretoken(&self, txt: &str, num: bool, stpwd: bool) -> Vec<String> {
        // RAGFlow Dealer.pretoken pattern: punctuation/symbol characters are
        // remapped to "#" then dropped. A token consisting solely of
        // punctuation/symbols (no CJK, no alphanumeric) is classified as such.
        let is_symbol = |t: &str| {
            t.chars().count() == 1
                && !t.chars().next().unwrap().is_alphanumeric()
                && !is_cjk(t.chars().next().unwrap())
        };
        let mut res = Vec::new();
        for t in tokenize(txt) {
            let is_digit_only = t.chars().all(|c| c.is_ascii_digit());
            if (stpwd && self.stop_words.contains(&t)) || (is_digit_only && !num) {
                continue;
            }
            if is_symbol(&t) {
                continue; // "#" remap then drop
            }
            if !t.is_empty() {
                res.push(t);
            }
        }
        res
    }

    /// Merge runs of one-character terms into phrases (mirrors token_merge:
    /// head bigram when first term is single and second is CJK, then greedy
    /// runs of one_term ≤ 4, split 5+ runs into bigrams).
    pub fn token_merge(&self, tks: &[String]) -> Vec<String> {
        fn one_term(t: &str) -> bool {
            t.chars().count() == 1 || regex::Regex::new(r"^[0-9a-z]{1,2}$").unwrap().is_match(t)
        }
        let mut res: Vec<String> = Vec::new();
        let mut i = 0;
        while i < tks.len() {
            if i == 0
                && one_term(&tks[i])
                && tks.len() > 1
                && (tks[i + 1].chars().count() > 1
                    && !tks[i + 1].chars().next().unwrap().is_ascii_alphanumeric())
            {
                res.push(format!("{} {}", tks[0], tks[1]));
                i = 2;
                continue;
            }
            let mut j = i;
            while j < tks.len()
                && !tks[j].is_empty()
                && !self.stop_words.contains(&tks[j])
                && one_term(&tks[j])
            {
                j += 1;
            }
            if j - i > 1 {
                if j - i < 5 {
                    res.push(tks[i..j].join(" "));
                    i = j;
                } else {
                    res.push(tks[i..i + 2].join(" "));
                    i += 2;
                }
            } else {
                if !tks[i].is_empty() {
                    res.push(tks[i].clone());
                }
                i += 1;
            }
        }
        res.into_iter().filter(|t| !t.is_empty()).collect()
    }

    /// NER category weight (mirrors Dealer.ner + weights.ner):
    /// numbers → 2, short letters → 0.01, unknown → 1, known → category map
    /// with toxic=2, func=1, corp/loca/sch/stock=3, firstnm=1.
    fn ner(&self, t: &str) -> f64 {
        let num_pattern = regex::Regex::new(r"^[0-9,.]{2,}$").unwrap();
        let short_letter = regex::Regex::new(r"^[a-z]{1,2}$").unwrap();
        if num_pattern.is_match(t) {
            return 2.0;
        }
        if short_letter.is_match(t) {
            return 0.01;
        }
        match self.ne.get(t).map(String::as_str) {
            None => 1.0,
            Some("toxic") => 2.0,
            Some("func") => 1.0,
            Some("corp") | Some("loca") | Some("sch") | Some("stock") => 3.0,
            Some("firstnm") => 1.0,
            Some(_) => 1.0,
        }
    }

    /// POS-tag weight proxy (mirrors Dealer.postag, which uses jieba
    /// `rag_tokenizer.tag`): pronouns/particles (r/c/d) → 0.3, place/org
    /// nouns (ns/nt) → 3, common nouns (n) → 2, numbers → 2, else 1.
    ///
    /// jieba is unavailable in Rust, so the tag is approximated from the
    /// token surface: location/org suffixes imply ns/nt, pure CJK tokens of
    /// length ≥ 2 imply a noun, leading digits imply a numeral, and a small
    /// closed set of pronouns/particles maps to r/c/d.
    fn postag(&self, t: &str) -> f64 {
        let num_prefix = regex::Regex::new(r"^[0-9-]").unwrap();
        if num_prefix.is_match(t) {
            return 2.0;
        }
        // ns/nt suffixes — the same set RAGFlow's jieba dictionary tags as
        // place names (ns) / organization names (nt).
        let ns_nt_suffix = [
            "市",
            "省",
            "县",
            "区",
            "镇",
            "乡",
            "村",
            "国",
            "州",
            "港",
            "岛",
            "河",
            "江",
            "湖",
            "山",
            "路",
            "街",
            "公司",
            "大学",
            "学院",
            "集团",
            "银行",
            "医院",
            "政府",
            "部",
            "局",
            "委",
            "所",
            "中心",
            "研究院",
            "联盟",
        ];
        if ns_nt_suffix.iter().any(|s| t.ends_with(s)) {
            return 3.0;
        }
        // r/c/d closed set (pronouns / particles / adverbs)
        let func_words = [
            "你",
            "我",
            "他",
            "她",
            "它",
            "这",
            "那",
            "哪",
            "谁",
            "什么",
            "怎么",
            "为什么",
            "如何",
            "怎样",
            "哪里",
            "哪儿",
            "何时",
            "哪些",
            "哪个",
            "多少",
            "是否",
            "是不是",
            "有没有",
            "吗",
            "呢",
            "吧",
            "啊",
            "呀",
            "咋",
            "的",
            "了",
            "着",
            "过",
            "就",
            "都",
            "也",
            "很",
            "太",
            "非常",
            "已经",
            "正在",
            "将",
            "会",
            "能",
            "可以",
            "应该",
        ];
        if func_words.contains(&t) {
            return 0.3;
        }
        // Common nouns: pure CJK tokens with ≥ 2 chars
        if t.chars().count() >= 2 && t.chars().all(is_cjk) {
            return 2.0;
        }
        1.0
    }

    /// Split a query into tokens, merging consecutive English tokens into
    /// one phrase — mirrors `Dealer.split`. Tokens whose NER category is
    /// "func" are exempt from merging (function words stay separate).
    pub fn split(&self, txt: &str) -> Vec<String> {
        fn ends_with_alpha(t: &str) -> bool {
            t.chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphabetic())
        }
        let mut tks: Vec<String> = Vec::new();
        for t in txt.split_whitespace() {
            let is_func = self.ne.get(t).map(String::as_str) == Some("func");
            if let Some(last) = tks.last_mut() {
                let last_func = self.ne.get(last.as_str()).map(String::as_str) == Some("func");
                if ends_with_alpha(last) && ends_with_alpha(t) && !is_func && !last_func {
                    last.push(' ');
                    last.push_str(t);
                    continue;
                }
            }
            tks.push(t.to_string());
        }
        tks
    }

    /// Term-frequency proxy (mirrors Dealer.freq): number-space → 3, letters
    /// → 300, else max(freq, 10). Resource-less fallback keeps 10.
    fn freq(&self, t: &str) -> f64 {
        let num_space = regex::Regex::new(r"^[0-9. -]{2,}$").unwrap();
        let letter = regex::Regex::new(r"^[a-z. -]+$").unwrap();
        if num_space.is_match(t) {
            return 3.0;
        }
        if self.df.contains_key(t) {
            return (self.df[t] + 3.0).max(10.0);
        }
        if letter.is_match(t) {
            return 300.0;
        }
        10.0
    }

    /// Document-frequency proxy (mirrors Dealer.df): number-space → 5,
    /// known → df+3, letters → 300, else 3.
    fn df(&self, t: &str) -> f64 {
        let num_space = regex::Regex::new(r"^[0-9. -]{2,}$").unwrap();
        let letter = regex::Regex::new(r"^[a-z. -]+$").unwrap();
        if num_space.is_match(t) {
            return 5.0;
        }
        if let Some(v) = self.df.get(t) {
            return v + 3.0;
        }
        if letter.is_match(t) {
            return 300.0;
        }
        3.0
    }

    fn idf(s: f64, n: f64) -> f64 {
        (10.0 + (n - s + 0.5) / (s + 0.5)).log10()
    }

    /// Compute normalized per-term weights for a token list. When
    /// `preprocess` is true each token is pre-tokenized + merged first
    /// (mirrors Dealer.weights).
    pub fn weights(&self, tks: &[String], preprocess: bool) -> Vec<(String, f64)> {
        let mut tw: Vec<(String, f64)> = Vec::new();
        let compute = |tt: &[String], tw: &mut Vec<(String, f64)>| {
            let idf1: Vec<f64> = tt
                .iter()
                .map(|t| Self::idf(self.freq(t), 10_000_000.0))
                .collect();
            let idf2: Vec<f64> = tt
                .iter()
                .map(|t| Self::idf(self.df(t), 1_000_000_000.0))
                .collect();
            for (i, t) in tt.iter().enumerate() {
                let w = (0.3 * idf1[i] + 0.7 * idf2[i]) * self.ner(t) * self.postag(t);
                tw.push((t.clone(), w));
            }
        };
        if !preprocess {
            compute(tks, &mut tw);
        } else {
            for tk in tks {
                let tt = self.token_merge(&self.pretoken(tk, true, true));
                compute(&tt, &mut tw);
            }
        }
        let s: f64 = tw.iter().map(|(_, w)| w).sum();
        if s <= 0.0 {
            return tw;
        }
        tw.into_iter().map(|(t, w)| (t, w / s)).collect()
    }

    /// Convert a token list into a weighted token dict — mirrors
    /// `Query.token_similarity`'s `to_dict`: unigrams get 0.4× their weight,
    /// adjacent bigrams get 0.6× the max of the two weights.
    pub fn weighted_token_dict(&self, tks: &[String]) -> HashMap<String, f64> {
        let mut d = HashMap::new();
        let wts = self.weights(tks, false);
        for (i, (t, c)) in wts.iter().enumerate() {
            let e = d.entry(t.clone()).or_insert(0.0);
            *e += c * 0.4;
            if i + 1 < wts.len() {
                let (_t, _c) = &wts[i + 1];
                let bigram = format!("{t}{_t}");
                let e = d.entry(bigram).or_insert(0.0);
                *e += c.max(*_c) * 0.6;
            }
        }
        d
    }

    /// Token-dict similarity — mirrors `Query.similarity`: the summed query
    /// weights found in the doc, divided by the summed query weights
    /// (s / q), with a 1e-9 floor. Score is 0..1.
    pub fn dict_similarity(qtwt: &HashMap<String, f64>, dtwt: &HashMap<String, f64>) -> f64 {
        let mut s = 1e-9;
        for (k, v) in qtwt {
            if dtwt.contains_key(k) {
                s += v;
            }
        }
        let q: f64 = 1e-9 + qtwt.values().sum::<f64>();
        s / q
    }

    /// Token similarity between one query token list and many doc token
    /// lists — mirrors `Query.token_similarity` (returns one score per doc).
    pub fn token_similarity(&self, atks: &[String], btkss: &[Vec<String>]) -> Vec<f64> {
        let atks = self.weighted_token_dict(atks);
        btkss
            .iter()
            .map(|tks| {
                let dtwt = self.weighted_token_dict(tks);
                Self::dict_similarity(&atks, &dtwt)
            })
            .collect()
    }

    /// Hybrid similarity — mirrors `Query.hybrid_similarity`: cosine of the
    /// query vector against each doc vector weighted by `vtweight`, plus
    /// token similarity weighted by `tkweight`. When the vector sum is zero
    /// only token similarity is returned.
    pub fn hybrid_similarity(
        &self,
        avec: &[f32],
        bvecs: &[Vec<f32>],
        atks: &[String],
        btkss: &[Vec<String>],
        tkweight: f64,
        vtweight: f64,
    ) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
        let sims: Vec<f64> = bvecs
            .iter()
            .map(|bvec| {
                if avec.is_empty() || avec.len() != bvec.len() {
                    return 0.0;
                }
                let (mut dot, mut na, mut nb) = (0.0_f64, 0.0_f64, 0.0_f64);
                for (a, b) in avec.iter().zip(bvec.iter()) {
                    dot += (*a as f64) * (*b as f64);
                    na += (*a as f64) * (*a as f64);
                    nb += (*b as f64) * (*b as f64);
                }
                if na == 0.0 || nb == 0.0 {
                    0.0
                } else {
                    dot / (na.sqrt() * nb.sqrt())
                }
            })
            .collect();
        let tksim = self.token_similarity(atks, btkss);
        let vec_sum: f64 = sims.iter().sum();
        if vec_sum == 0.0 {
            return (tksim.clone(), tksim, sims);
        }
        let fused: Vec<f64> = sims
            .iter()
            .zip(tksim.iter())
            .map(|(v, t)| v * vtweight + t * tkweight)
            .collect();
        (fused, tksim, sims)
    }
}

impl Default for TermWeightComputer {
    fn default() -> Self {
        Self::new()
    }
}

// ── Query Rewriting ─────────────────────────────────────────────

/// Query rewriter — cleans and expands queries for better retrieval.
pub struct QueryRewriter {
    synonyms: SynonymDict,
}

impl QueryRewriter {
    pub fn new() -> Self {
        Self {
            synonyms: SynonymDict::new(),
        }
    }

    /// Rewrite a query for better search results.
    /// Steps: 1) clean 2) expand synonyms 3) weight key terms
    pub fn rewrite(&self, query: &str) -> String {
        // Step 1: Clean — remove common filler phrases
        let cleaned = clean_query(query);

        // Step 2: Remove question words at the beginning
        let no_qw = remove_question_words(&cleaned);

        // Step 3: Expand with synonyms
        self.synonyms.expand(&no_qw, 5)
    }

    /// Generate multiple query variations for multi-hop retrieval.
    pub fn variations(&self, query: &str, count: usize) -> Vec<String> {
        let mut vars = vec![query.to_string()];

        // Add cleaned version
        let cleaned = clean_query(query);
        if cleaned != query {
            vars.push(cleaned.clone());
        }

        // Add synonym-expanded version
        let expanded = self.synonyms.expand(&cleaned, 3);
        if expanded != cleaned {
            vars.push(expanded);
        }

        // Add key-term-only version
        let key_terms = extract_key_terms(&cleaned);
        if !key_terms.is_empty() && key_terms != cleaned {
            vars.push(key_terms);
        }

        vars.truncate(count);
        vars
    }
}

impl Default for QueryRewriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Clean a query: remove filler phrases and normalize.
fn clean_query(query: &str) -> String {
    let remove_patterns = [
        "please ",
        "can you ",
        "could you ",
        "would you ",
        "tell me ",
        "show me ",
        "give me ",
        "find me ",
        "i want to know ",
        "i would like to know ",
        "help me ",
        "explain to me ",
    ];

    let mut cleaned = query.to_lowercase();
    for pat in &remove_patterns {
        cleaned = cleaned.replacen(pat, "", 1);
    }
    cleaned.trim().to_string()
}

/// Remove leading question words.
fn remove_question_words(query: &str) -> String {
    let qw = [
        "what ", "how ", "why ", "when ", "where ", "who ", "which ", "is ", "are ", "do ",
        "does ", "did ",
    ];
    let mut result = query.to_lowercase();
    for w in &qw {
        if result.starts_with(w) {
            result = result[w.len()..].to_string();
            break;
        }
    }
    result.trim().to_string()
}

/// Extract key terms (nouns and significant words).
fn extract_key_terms(query: &str) -> String {
    tokenize(query)
        .iter()
        .filter(|w| w.len() > 3)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}



// ── rag_tokenizer core (rag/nlp/rag_tokenizer.py) ─────────────────
//
// RAGFlow's `rag_tokenizer.py` is a thin wrapper over the compiled
// `infinity.rag_tokenizer` module (C++). We re-implement the parts the
// project actually consumes — tokenize / fine_grained_tokenize /
// is_chinese / is_number / is_alphabet / naive_qie / strQ2B / tradi2simp —
// as pure-Rust approximations with the same observable contract:
//
//   * `tokenize(txt)` returns space-joined tokens; CJK characters become
//     unigram + adjacent-bigram tokens ("中文" → "中 文 中文"), Latin words
//     are kept whole and lowercased, everything else is dropped.
//   * `fine_grained_tokenize(tks)` re-splits CJK-bearing tokens into
//     single characters (used for fuzzy/partial matching).

/// Tokenize text the way `rag_tokenizer.tokenize` does, returning a
/// space-joined token string. CJK runs produce unigrams + bigrams; Latin
/// words are lowercased and kept whole; stop words are NOT removed here
/// (that happens in `TermWeightComputer::pretoken`, mirroring RAGFlow).
pub fn rag_tokenize(text: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut alnum = String::new();
    let mut cjk: Vec<char> = Vec::new();

    let flush_alnum = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            out.push(std::mem::take(buf));
        } else {
            buf.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        out.extend(run.iter().map(|c| c.to_string()));
        out.extend(run.windows(2).map(|w| w.iter().collect::<String>()));
        run.clear();
    };

    for ch in text.to_lowercase().chars() {
        if is_cjk(ch) {
            flush_alnum(&mut alnum, &mut tokens);
            cjk.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk, &mut tokens);
            alnum.push(ch);
        } else {
            flush_alnum(&mut alnum, &mut tokens);
            flush_cjk(&mut cjk, &mut tokens);
        }
    }
    flush_alnum(&mut alnum, &mut tokens);
    flush_cjk(&mut cjk, &mut tokens);
    tokens.join(" ")
}

/// Fine-grained tokenization: split every token containing CJK characters
/// into single characters (space-joined). Mirrors
/// `rag_tokenizer.fine_grained_tokenize`'s role in query expansion.
pub fn rag_fine_grained_tokenize(tks: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for tk in tks.split_whitespace() {
        if tk.chars().any(is_cjk) {
            out.extend(tk.chars().map(|c| c.to_string()));
        } else {
            out.push(tk.to_string());
        }
    }
    out.join(" ")
}

/// Whether a text is mostly Chinese — mirrors `rag/nlp/__init__.py
/// is_chinese`: fraction of chars in U+4E00..U+9FFF > 0.2.
pub fn is_chinese(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let total = text.chars().count();
    let chinese = text
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .count();
    chinese as f64 / total as f64 > 0.2
}

/// Whether a string is numeric (digits, with optional commas/points/percent)
/// — approximation of `rag_tokenizer.is_number`.
pub fn is_number(s: &str) -> bool {
    let cleaned: String = s
        .chars()
        .filter(|c| !matches!(c, ',' | '.' | '%' | ' ' | '．'))
        .collect();
    !cleaned.is_empty() && cleaned.chars().all(|c| c.is_ascii_digit())
}

/// Whether a string is purely alphabetical — `rag_tokenizer.is_alphabet`.
pub fn is_alphabet(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic())
}

/// Naive segmentation — `rag_tokenizer.naive_qie`: quick split where every
/// CJK character becomes its own token and Latin runs stay whole.
pub fn naive_qie(txt: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut alnum = String::new();
    let flush = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            out.push(std::mem::take(buf));
        } else {
            buf.clear();
        }
    };
    for ch in txt.to_lowercase().chars() {
        if is_cjk(ch) {
            flush(&mut alnum, &mut out);
            out.push(ch.to_string());
        } else if ch.is_alphanumeric() {
            alnum.push(ch);
        } else {
            flush(&mut alnum, &mut out);
        }
    }
    flush(&mut alnum, &mut out);
    out.join(" ")
}

/// Full-width → half-width conversion — `rag_tokenizer.strQ2B`.
/// U+FF01..U+FF5E map onto U+0021..U+007E; U+3000 (ideographic space) → ' '.
pub fn str_q2b(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{3000}' => ' ',
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// Traditional → Simplified Chinese conversion — `rag_tokenizer.tradi2simp`.
///
/// RAGFlow uses OpenCC; this is a dependency-free approximation covering the
/// most frequent traditional characters (a curated subset of OpenCC's
/// T2S table, char-by-char). Unknown characters pass through unchanged.
pub fn tradi2simp(text: &str) -> String {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static TABLE: OnceLock<HashMap<char, char>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        TRADI2SIMP_PAIRS
            .iter()
            .filter_map(|pair| {
                let mut cs = pair.chars();
                let t = cs.next()?;
                let s = cs.next()?;
                Some((t, s))
            })
            .collect()
    });
    text.chars()
        .map(|c| table.get(&c).copied().unwrap_or(c))
        .collect()
}

/// Traditional→Simplified pair table (traditional char followed by its
/// simplified form). Curated subset of OpenCC T2S covering common
/// vocabulary; see `tradi2simp` for caveats.
const TRADI2SIMP_PAIRS: &[&str] = &[
    "愛爱", "礙碍", "罷罢", "擺摆", "敗败", "辦办", "幫帮", "飽饱", "寶宝", "報报", "輩辈", "貝贝",
    "備备", "筆笔", "幣币", "閉闭", "邊边", "編编", "變变", "辯辩", "標标", "別别", "賓宾", "餅饼",
    "撥拨", "補补", "財财", "參参", "殘残", "慘惨", "燦灿", "倉仓", "艙舱", "蒼苍", "廁厕", "側侧",
    "冊册", "測测", "層层", "產产", "長长", "償偿", "廠厂", "場场", "暢畅", "車车", "徹彻", "塵尘",
    "稱称", "誠诚", "懲惩", "遲迟", "齒齿", "衝冲", "蟲虫", "醜丑", "籌筹", "觸触", "處处", "傳传",
    "創创", "錘锤", "純纯", "詞词", "辭辞", "聰聪", "從从", "錯错", "達达", "帶带", "貸贷", "擔担",
    "單单", "彈弹", "當当", "擋挡", "黨党", "檔档", "導导", "島岛", "燈灯", "敵敌", "遞递", "點点",
    "電电", "調调", "東东", "動动", "凍冻", "鬥斗", "獨独", "讀读", "斷断", "隊队", "對对", "噸吨",
    "奪夺", "額额", "惡恶", "餓饿", "兒儿", "爾尔", "發发", "罰罚", "煩烦", "範范", "飯饭", "飛飞",
    "廢废", "費费", "紛纷", "奮奋", "豐丰", "風风", "馮冯", "諷讽", "鳳凤", "膚肤", "輔辅", "復复",
    "該该", "蓋盖", "乾干", "趕赶", "幹干", "綱纲", "崗岗", "鋼钢", "個个", "給给", "溝沟", "購购",
    "夠够", "構构", "穀谷", "顧顾", "掛挂", "關关", "觀观", "館馆", "慣惯", "貫贯", "廣广", "歸归",
    "龜龟", "規规", "軌轨", "櫃柜", "貴贵", "滾滚", "國国", "過过", "還还", "韓韩", "漢汉", "號号",
    "賀贺", "紅红", "後后", "護护", "戶户", "華华", "畫画", "話话", "懷怀", "壞坏", "歡欢", "環环",
    "緩缓", "換换", "黃黄", "揮挥", "輝辉", "會会", "匯汇", "繪绘", "雞鸡", "積积", "機机", "極极",
    "幾几", "擠挤", "計计", "記记", "紀纪", "際际", "劑剂", "濟济", "繼继", "夾夹", "價价", "駕驾",
    "堅坚", "殲歼", "間间", "艱艰", "監监", "揀拣", "儉俭", "檢检", "減减", "簡简", "見见", "薦荐",
    "賤贱", "艦舰", "漸渐", "鍵键", "踐践", "講讲", "獎奖", "將将", "醬酱", "膠胶", "驕骄", "腳脚",
    "攪搅", "繳缴", "轎轿", "較较", "階阶", "節节", "傑杰", "潔洁", "結结", "屆届", "緊紧", "錦锦",
    "謹谨", "盡尽", "勁劲", "進进", "晉晋", "驚惊", "經经", "競竞", "淨净", "徑径", "靜静", "鏡镜",
    "糾纠", "舊旧", "舉举", "劇剧", "據据", "懼惧", "鋸锯", "捲卷", "決决", "絕绝", "覺觉", "軍军",
    "開开", "凱凯", "殼壳", "課课", "庫库", "褲裤", "誇夸", "塊块", "寬宽", "礦矿", "虧亏", "潰溃",
    "擴扩", "闊阔", "來来", "賴赖", "蘭兰", "攔拦", "欄栏", "藍蓝", "籃篮", "覽览", "爛烂", "濫滥",
    "撈捞", "勞劳", "樂乐", "類类", "淚泪", "離离", "禮礼", "裏里", "曆历", "歷历", "隸隶", "連连",
    "聯联", "臉脸", "練练", "煉炼", "戀恋", "鏈链", "涼凉", "兩两", "遼辽", "療疗", "瞭了", "獵猎",
    "鄰邻", "臨临", "齡龄", "鈴铃", "領领", "嶺岭", "劉刘", "龍龙", "籠笼", "聾聋", "壟垄", "樓楼",
    "摟搂", "盧卢", "廬庐", "蘆芦", "爐炉", "魯鲁", "陸陆", "錄录", "亂乱", "倫伦", "輪轮", "論论",
    "羅罗", "邏逻", "騾骡", "驢驴", "呂吕", "鋁铝", "綠绿", "濾滤", "絡络", "馬马", "碼码", "罵骂",
    "嗎吗", "買买", "麥麦", "賣卖", "脈脉", "瞞瞒", "滿满", "貓猫", "貿贸", "沒没", "門门", "悶闷",
    "們们", "夢梦", "彌弥", "謎谜", "綿绵", "麵面", "廟庙", "滅灭", "鳴鸣", "謬谬", "謀谋", "畝亩",
    "納纳", "難难", "腦脑", "鬧闹", "內内", "擬拟", "釀酿", "鳥鸟", "聶聂", "寧宁", "紐纽", "農农",
    "濃浓", "諾诺", "歐欧", "毆殴", "嘔呕", "盤盘", "拋抛", "賠赔", "噴喷", "鵬鹏", "騙骗", "飄飘",
    "頻频", "評评", "憑凭", "潑泼", "撲扑", "鋪铺", "樸朴", "譜谱", "齊齐", "騎骑", "啟启", "氣气",
    "棄弃", "牽牵", "鉛铅", "謙谦", "簽签", "錢钱", "潛潜", "淺浅", "譴谴", "槍枪", "強强", "牆墙",
    "搶抢", "僑侨", "橋桥", "竅窍", "竊窃", "親亲", "寢寝", "輕輕", "傾倾", "請请", "慶庆", "窮穷",
    "瓊琼", "區区", "驅驱", "趨趋", "權权", "勸劝", "卻却", "確确", "鵲鹊", "讓让", "饒饶", "繞绕",
    "熱热", "認认", "榮荣", "軟软", "銳锐", "潤润", "灑洒", "賽赛", "傘伞", "喪丧", "掃扫", "澀涩",
    "殺杀", "紗纱", "篩筛", "曬晒", "刪删", "閃闪", "陝陕", "傷伤", "賞赏", "燒烧", "紹绍", "捨舍",
    "設设", "攝摄", "審审", "嬸婶", "腎肾", "聲声", "勝胜", "聖圣", "屍尸", "師师", "詩诗", "濕湿",
    "獅狮", "時时", "識识", "實实", "蝕蚀", "駛驶", "勢势", "視视", "試试", "飾饰", "適适", "釋释",
    "壽寿", "獸兽", "書书", "輸输", "贖赎", "屬属", "術术", "樹树", "數数", "豎竖", "帥帅", "雙双",
    "誰谁", "稅税", "順顺", "說说", "碩硕", "絲丝", "飼饲", "鬆松", "誦诵", "蘇苏", "訴诉", "雖虽",
    "隨随", "歲岁", "孫孙", "損损", "縮缩", "鎖锁", "臺台", "態态", "貪贪", "灘滩", "壇坛", "談谈",
    "嘆叹", "湯汤", "濤涛", "討讨", "騰腾", "題题", "體体", "條条", "貼贴", "鐵铁", "聽听", "銅铜",
    "統统", "頭头", "禿秃", "圖图", "塗涂", "團团", "脫脱", "駝驼", "橢椭", "彎弯", "灣湾", "頑顽",
    "萬万", "網网", "為为", "圍围", "違违", "維维", "偉伟", "偽伪", "衛卫", "謂谓", "溫温", "聞闻",
    "紋纹", "穩稳", "問问", "窩窝", "臥卧", "烏乌", "汙污", "無无", "吳吴", "務务", "誤误", "霧雾",
    "習习", "襲袭", "係系", "細细", "戲戏", "蝦虾", "峽峡", "狹狭", "轄辖", "鮮鲜", "纖纤", "鹹咸",
    "賢贤", "銜衔", "顯显", "險险", "縣县", "現现", "線线", "憲宪", "餡馅", "羨羡", "獻献", "鄉乡",
    "詳详", "響响", "項项", "銷销", "蕭萧", "曉晓", "協协", "脅胁", "挾挟", "寫写", "謝谢", "興兴",
    "繡绣", "虛虚", "許许", "敘叙", "續续", "懸悬", "選选", "學学", "尋寻", "詢询", "訓训", "訊讯",
    "壓压", "鴉鸦", "鴨鸭", "啞哑", "亞亚", "訝讶", "煙烟", "嚴严", "顏颜", "鹽盐", "豔艳", "厭厌",
    "驗验", "揚扬", "陽阳", "楊杨", "養养", "樣样", "搖摇", "遙遥", "藥药", "爺爷", "業业", "葉叶",
    "頁页", "醫医", "儀仪", "遺遗", "義义", "億亿", "憶忆", "藝艺", "議议", "異异", "譯译", "誼谊",
    "陰阴", "銀银", "飲饮", "隱隐", "應应", "嬰婴", "鷹鹰", "營营", "贏赢", "擁拥", "湧涌", "優优",
    "憂忧", "郵邮", "猶犹", "遊游", "誘诱", "於于", "魚鱼", "漁渔", "與与", "語语", "鬱郁", "獄狱",
    "預预", "禦御", "園园", "員员", "圓圆", "緣缘", "遠遠", "願愿", "約约", "悅悦", "閱阅", "雲云",
    "勻匀", "運运", "蘊蕴", "雜杂", "災灾", "載载", "讚赞", "暫暂", "贊赞", "髒脏", "棗枣", "責责",
    "擇择", "澤泽", "賊贼", "贈赠", "詐诈", "齋斋", "債债", "斬斩", "盞盏", "佔占", "戰战", "張张",
    "漲涨", "帳帐", "賬账", "趙赵", "這这", "針针", "偵侦", "診诊", "陣阵", "鎮镇", "爭争", "徵征",
    "證证", "鄭郑", "織织", "執执", "職职", "紙纸", "製制", "質质", "終终", "鐘钟", "腫肿", "種种",
    "眾众", "軸轴", "晝昼", "皺皱", "豬猪", "駐驻", "築筑", "專专", "磚砖", "轉转", "賺赚", "莊庄",
    "裝装", "壯壮", "狀状", "墜坠", "準准", "濁浊", "資资", "綜综", "總总", "縱纵", "組组", "鑽钻",
    "麼么",
];

/// Whether query text is mostly English — mirrors `rag/nlp/__init__.py
/// is_english`: >80% of non-empty tokens fully match the ASCII set.
pub fn is_english_query(texts: &str) -> bool {
    let tokens: Vec<&str> = texts
        .split(|c: char| c.is_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }
    let eng = tokens
        .iter()
        .filter(|t| {
            t.chars().all(|c| {
                c.is_ascii()
                    && (c.is_alphanumeric()
                        || matches!(
                            c,
                            '.' | ','
                                | ':'
                                | ';'
                                | '\''
                                | '/'
                                | '"'
                                | '?'
                                | '<'
                                | '>'
                                | '!'
                                | '('
                                | ')'
                                | '-'
                        ))
            })
        })
        .count();
    eng as f64 / tokens.len() as f64 > 0.8
}

// ── Query normalization (common/query_base.py QueryBase) ──────────

/// Insert spaces between English and Chinese segments —
/// `QueryBase.add_space_between_eng_zh`.
pub fn add_space_between_eng_zh(txt: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static RE_ENG_NUM_ZH: OnceLock<Regex> = OnceLock::new();
    static RE_ENG_ZH: OnceLock<Regex> = OnceLock::new();
    static RE_ZH_ENG_NUM: OnceLock<Regex> = OnceLock::new();
    static RE_ZH_ENG: OnceLock<Regex> = OnceLock::new();
    let mut out = txt.to_string();
    // (ENG/ENG+NUM) + ZH
    out = RE_ENG_NUM_ZH
        .get_or_init(|| Regex::new(r"([A-Za-z]+[0-9]+)([\u{4e00}-\u{9fa5}]+)").unwrap())
        .replace_all(&out, "$1 $2")
        .to_string();
    // ENG + ZH
    out = RE_ENG_ZH
        .get_or_init(|| Regex::new(r"([A-Za-z])([\u{4e00}-\u{9fa5}]+)").unwrap())
        .replace_all(&out, "$1 $2")
        .to_string();
    // ZH + (ENG/ENG+NUM)
    out = RE_ZH_ENG_NUM
        .get_or_init(|| Regex::new(r"([\u{4e00}-\u{9fa5}]+)([A-Za-z]+[0-9]+)").unwrap())
        .replace_all(&out, "$1 $2")
        .to_string();
    // ZH + ENG
    out = RE_ZH_ENG
        .get_or_init(|| Regex::new(r"([\u{4e00}-\u{9fa5}]+)([A-Za-z])").unwrap())
        .replace_all(&out, "$1 $2")
        .to_string();
    out
}

/// Strip question/filler words — `QueryBase.rmWWW`. Two regex passes: the
/// Chinese question-word pattern and the English filler-word pattern; if the
/// result is empty the original text is returned.
pub fn rm_www(txt: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static ZH: OnceLock<Regex> = OnceLock::new();
    static EN: OnceLock<Regex> = OnceLock::new();
    let zh = ZH.get_or_init(|| {
        Regex::new(r"是*(怎么办|什么样的|哪家|一下|那家|请问|啥样|咋样了|什么时候|何时|何地|何人|是否|是不是|多少|哪里|怎么|哪儿|怎么样|如何|哪些|是啥|啥是|啊|吗|呢|吧|咋|什么|有没有|呀|谁|哪位|哪个)是*").unwrap()
    });
    let en = EN.get_or_init(|| {
        Regex::new(r"(?i)(^| )(what|who|how|which|where|why)('re|'s)? |(^| )('s|'re|is|are|were|was|do|does|did|don't|doesn't|didn't|has|have|be|there|you|me|your|my|mine|just|please|may|i|should|would|wouldn't|will|won't|done|go|for|with|so|the|a|an|by|i'm|it's|he's|she's|they|they're|you're|as|on|in|at|up|out|down|of|to|or|and|if) ").unwrap()
    });
    let mut out = zh.replace_all(txt, "").to_string();
    out = en.replace_all(&out, " ").to_string();
    out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.is_empty() { txt.to_string() } else { out }
}

/// Escape special characters for the doc-store query language —
/// `QueryBase.sub_special_char`: strip single quotes, backslash-escape
/// `: { } / [ ] - * ? " ( ) | + ~ ^`.
pub fn sub_special_char(line: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new("([:\\{\\}/\\[\\]\\-\\*\\?\\\"\\(\\)\\|\\+~\\^])").unwrap());
    re.replace_all(&line.replace('\'', ""), |caps: &regex::Captures| {
        format!("\\{}", &caps[1])
    })
    .to_string()
    .trim()
    .to_string()
}

/// Full query normalization pipeline — mirrors the head of
/// `FulltextQueryer.question`: add spaces between EN/ZH, lowercase,
/// full-width → half-width, traditional → simplified, drop filler words.
pub fn normalize_query(question: &str) -> String {
    let spaced = add_space_between_eng_zh(question);
    let cleaned = tradi2simp(&str_q2b(&spaced.to_lowercase()));
    let cleaned = rm_www(&cleaned);
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ── Keyword query builder (rag/nlp/query.py FulltextQueryer) ──────

/// Result of `build_keyword_query`: an ES/Infinity-style weighted query
/// string plus the flat keyword list used for hybrid scoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordQuery {
    /// Weighted query string (`(term)^w (term2)^w ...` joined with OR).
    pub query: String,
    /// Flat keyword list (weighted terms + synonyms + fine-grained tokens).
    pub keywords: Vec<String>,
}

/// Whether a token needs fine-grained re-tokenization —
/// `FulltextQueryer.need_fine_grained_tokenize`: len ≥ 3 and not a pure
/// `[0-9a-z.+#_*-]` token.
fn need_fine_grained_tokenize(tk: &str) -> bool {
    if tk.chars().count() < 3 {
        return false;
    }
    let pure = regex::Regex::new(r"^[0-9a-z\.\+#_*\-]+$").unwrap();
    !pure.is_match(tk)
}

/// Build a keyword query from a question — the Chinese path of
/// `FulltextQueryer.question`: normalize → split → per-token weights →
/// fine-grained tokens + synonyms → weighted query string.
pub fn build_keyword_query(question: &str) -> KeywordQuery {
    let tw = TermWeightComputer::new();
    let syn = SynonymDict::new();
    let normalized = normalize_query(question);
    let mut qs: Vec<String> = Vec::new();
    let mut keywords: Vec<String> = Vec::new();

    for tt in tw.split(&normalized).into_iter().take(256) {
        if tt.is_empty() {
            continue;
        }
        if keywords.len() < 32 {
            keywords.push(tt.clone());
        }
        // Upstream `FulltextQueryer.question` calls `self.tw.weights([tt])`
        // with the default `preprocess=True`: pretokenize (CJK unigrams +
        // bigrams, stop-word removal) and merge runs into phrase tokens. A
        // raw CJK question has no whitespace, so preprocess=false would keep
        // it as one un-matchable term.
        let mut twts = tw.weights(std::slice::from_ref(&tt), true);
        twts.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut tms: Vec<String> = Vec::new();
        for (tk, w) in twts {
            // fine-grained tokens (length > 1 after cleaning)
            let mut sm: Vec<String> = Vec::new();
            if need_fine_grained_tokenize(&tk) {
                for m in rag_fine_grained_tokenize(&rag_tokenize(&tk)).split_whitespace() {
                    let cleaned = sub_special_char(m);
                    if cleaned.chars().count() > 1 {
                        sm.push(cleaned);
                    }
                }
            }
            if keywords.len() < 32 {
                keywords.push(tk.replace([' ', '\\', '"', '\''], ""));
                keywords.extend(sm.iter().cloned());
            }
            let tk_syns: Vec<String> = syn
                .lookup(&tk, 8)
                .into_iter()
                .map(|s| sub_special_char(&s))
                .collect();
            if keywords.len() < 32 {
                keywords.extend(tk_syns.iter().filter(|s| !s.is_empty()).cloned());
            }
            if keywords.len() >= 32 {
                break;
            }
            let tk_clean = sub_special_char(&tk);
            let tk_quoted = if tk_clean.contains(' ') {
                format!("\"{tk_clean}\"")
            } else {
                tk_clean.clone()
            };
            let expr = if tk_syns.is_empty() {
                tk_quoted
            } else {
                format!("({tk_quoted} OR ({} )^0.2)", tk_syns.join(" "))
            };
            let mut expr = expr;
            if !sm.is_empty() {
                expr = format!(
                    "{expr} OR \"{}\" OR (\"{}\"~2)^0.5",
                    sm.join(" "),
                    sm.join(" ")
                );
            }
            if !expr.trim().is_empty() {
                tms.push(format!("({expr})^{w}"));
            }
        }
        if !tms.is_empty() {
            qs.push(tms.join(" "));
        }
    }

    let query = if qs.is_empty() {
        normalized
    } else {
        qs.into_iter()
            .map(|q| format!("({q})"))
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    KeywordQuery { query, keywords }
}

// ── FulltextQueryer + MatchTextExpr (rag/nlp/query.py) ────────────
//
// Ports the remaining half of `rag/nlp/query.py`: the weighted query-field
// set, the `paragraph()` tag-content match expression and the text/paragraph
// matcher that evaluates a `MatchTextExpr` against a chunk's text fields.

/// `FulltextQueryer.query_fields` — the weighted fields `question()` and
/// `paragraph()` match against (`field^boost`).
pub const FULLTEXT_QUERY_FIELDS: &[&str] = &[
    "title_tks^10",
    "title_sm_tks^5",
    "important_kwd^30",
    "important_tks^20",
    "question_tks^20",
    "content_ltks^2",
    "content_sm_ltks",
];

/// `MatchTextExpr.extra_options` — `{"minimum_should_match": …,
/// "original_query": …}`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MatchTextOptions {
    pub minimum_should_match: Option<f64>,
    pub original_query: Option<String>,
}

/// `common/doc_store/doc_store_base.py::MatchTextExpr` — a weighted text
/// match expression over `fields`, with a candidate `topn` (Infinity uses
/// it; the in-memory matcher ignores it) and query options.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchTextExpr {
    pub fields: Vec<String>,
    pub matching_text: String,
    pub topn: usize,
    pub extra_options: MatchTextOptions,
}

impl MatchTextExpr {
    /// Project onto the doc-store expression shape (field boosts stripped;
    /// the doc store evaluates the raw query string).
    pub fn to_doc_store_expr(&self) -> crate::doc_store::MatchExpr {
        crate::doc_store::MatchExpr::Text {
            fields: self
                .fields
                .iter()
                .map(|field| field.split('^').next().unwrap_or(field).to_string())
                .collect(),
            matching_text: self.matching_text.clone(),
            topn: self.topn,
        }
    }
}

/// `rag/nlp/query.py::FulltextQueryer` — builds `MatchTextExpr`s and matches
/// them against chunk text fields.
pub struct FulltextQueryer {
    tw: TermWeightComputer,
    syn: SynonymDict,
    query_fields: Vec<String>,
}

impl Default for FulltextQueryer {
    fn default() -> Self {
        Self::new()
    }
}

impl FulltextQueryer {
    pub fn new() -> Self {
        Self {
            tw: TermWeightComputer::new(),
            syn: SynonymDict::new(),
            query_fields: FULLTEXT_QUERY_FIELDS
                .iter()
                .map(|field| (*field).to_string())
                .collect(),
        }
    }

    pub fn query_fields(&self) -> &[String] {
        &self.query_fields
    }

    /// `FulltextQueryer.question(txt, tbl="qa", min_match=0.6)` — wraps the
    /// keyword query builder in a `MatchTextExpr` over `query_fields`.
    pub fn question(&self, txt: &str, min_match: f64) -> (Option<MatchTextExpr>, Vec<String>) {
        let keyword_query = build_keyword_query(txt);
        if keyword_query.query.trim().is_empty() {
            return (None, keyword_query.keywords);
        }
        let expr = MatchTextExpr {
            fields: self.query_fields.clone(),
            matching_text: keyword_query.query,
            topn: 100,
            extra_options: MatchTextOptions {
                minimum_should_match: Some(min_match),
                original_query: Some(txt.to_string()),
            },
        };
        (Some(expr), keyword_query.keywords)
    }

    /// `FulltextQueryer.paragraph(content_tks, keywords=[], keywords_topn=30)`
    /// — the tag-content match expression: the given keywords are taken as
    /// quoted clauses plus the top weighted content tokens (with synonym
    /// OR-expansions and `^weight` boosts); `minimum_should_match` is
    /// `min(3, round(len(keywords) / 10))`.
    pub fn paragraph(
        &self,
        content_tks: &str,
        keywords: &[String],
        keywords_topn: usize,
    ) -> MatchTextExpr {
        let content_tokens: Vec<String> = content_tks
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let mut tks_w = self.tw.weights(&content_tokens, false);
        tks_w.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let origin_keywords = keywords.to_vec();
        let mut rendered: Vec<String> = keywords
            .iter()
            .map(|keyword| format!("\"{}\"", keyword.trim()))
            .collect();
        for (tk, weight) in tks_w.into_iter().take(keywords_topn) {
            let tk_syns: Vec<String> = self
                .syn
                .lookup(&tk, 8)
                .into_iter()
                .map(|syn| sub_special_char(&syn))
                .filter(|syn| !syn.is_empty())
                .map(|syn| rag_fine_grained_tokenize(&syn))
                .map(|syn| {
                    if syn.contains(' ') {
                        format!("\"{syn}\"")
                    } else {
                        syn
                    }
                })
                .collect();
            let mut tk = sub_special_char(&tk);
            if tk.contains(' ') {
                tk = format!("\"{tk}\"");
            }
            if !tk_syns.is_empty() {
                tk = format!("({tk} OR ({} )^0.2)", tk_syns.join(" "));
            }
            if !tk.trim().is_empty() {
                rendered.push(format!("{tk}^{weight}"));
            }
        }
        let keyword_count = rendered.len();
        // Python `round()` is round-half-to-even (upstream formula).
        let minimum_should_match =
            3.0_f64.min((keyword_count as f64 / 10.0).round_ties_even());
        MatchTextExpr {
            fields: self.query_fields.clone(),
            matching_text: rendered.join(" "),
            topn: 100,
            extra_options: MatchTextOptions {
                minimum_should_match: Some(minimum_should_match),
                original_query: Some(origin_keywords.join(" ")),
            },
        }
    }

    /// Score one document's text fields against a `MatchTextExpr`.
    pub fn match_score(&self, expr: &MatchTextExpr, fields: &HashMap<String, String>) -> f64 {
        match_text_score(expr, fields)
    }
}

/// Free-function form of `FulltextQueryer.paragraph`.
pub fn paragraph(content_tks: &str, keywords: &[String], keywords_topn: usize) -> MatchTextExpr {
    FulltextQueryer::new().paragraph(content_tks, keywords, keywords_topn)
}

/// Score a document (metadata field map) against a weighted `MatchTextExpr`
/// query string. Returns `0.0` when the document does not satisfy the
/// expression's `minimum_should_match` or matches no clause.
pub fn match_text_score(expr: &MatchTextExpr, fields: &HashMap<String, String>) -> f64 {
    let fields = FieldIndexes::build(&expr.fields, fields);
    if fields.is_empty() || expr.matching_text.trim().is_empty() {
        return 0.0;
    }
    let tokens = lex_query(&expr.matching_text);
    if tokens.is_empty() {
        return 0.0;
    }
    let mut parser = QueryParser { tokens, pos: 0 };
    let root = parser.parse_or();
    let clauses: Vec<&QueryNode> = match &root {
        QueryNode::Group { or: true, children } => children.iter().collect(),
        other => vec![other],
    };
    if clauses.is_empty() {
        return 0.0;
    }
    let mut matched = 0usize;
    let mut score = 0.0_f64;
    for clause in &clauses {
        let (hit, clause_score) = eval_query_node(clause, &fields);
        if hit {
            matched += 1;
            score += clause_score;
        }
    }
    let required = minimum_should_match_required(
        expr.extra_options.minimum_should_match,
        clauses.len(),
    );
    if matched < required || score <= 0.0 {
        0.0
    } else {
        score
    }
}

/// Whether the document matches the expression (positive score).
pub fn match_text_matches(expr: &MatchTextExpr, fields: &HashMap<String, String>) -> bool {
    match_text_score(expr, fields) > 0.0
}

fn minimum_should_match_required(msm: Option<f64>, clause_count: usize) -> usize {
    if clause_count == 0 {
        return 0;
    }
    match msm {
        None => 1,
        Some(value) if !value.is_finite() || value <= 0.0 => 0,
        Some(value) if value < 1.0 => {
            (((value * clause_count as f64).floor() as usize).max(1)).min(clause_count)
        }
        Some(value) => (value as usize).min(clause_count),
    }
}

// ── MatchTextExpr query DSL parser (Lucene-like subset) ───────────

#[derive(Debug, Clone, PartialEq)]
enum QueryToken {
    LParen,
    RParen,
    Or,
    And,
    Boost(f64),
    Slop(u32),
    Phrase(String),
    Term(String),
}

#[derive(Debug, Clone)]
enum QueryNode {
    Term(String),
    Phrase { tokens: Vec<String>, slop: u32 },
    Boost { node: Box<QueryNode>, weight: f64 },
    Group { or: bool, children: Vec<QueryNode> },
}

fn lex_query(query: &str) -> Vec<QueryToken> {
    let chars: Vec<char> = query.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                out.push(QueryToken::LParen);
                i += 1;
            }
            ')' => {
                out.push(QueryToken::RParen);
                i += 1;
            }
            '^' => {
                i += 1;
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_digit()
                        || chars[i] == '.'
                        || chars[i] == '-'
                        || chars[i] == '+')
                {
                    i += 1;
                }
                let raw: String = chars[start..i].iter().collect();
                out.push(QueryToken::Boost(raw.parse().unwrap_or(1.0)));
            }
            '~' => {
                i += 1;
                let start = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                let raw: String = chars[start..i].iter().collect();
                out.push(QueryToken::Slop(raw.parse().unwrap_or(0)));
            }
            '"' => {
                i += 1;
                let mut text = String::new();
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        text.push(chars[i + 1]);
                        i += 2;
                    } else if chars[i] == '"' {
                        i += 1;
                        break;
                    } else {
                        text.push(chars[i]);
                        i += 1;
                    }
                }
                out.push(QueryToken::Phrase(text));
            }
            _ => {
                let mut text = String::new();
                while i < chars.len() {
                    let current = chars[i];
                    if current.is_whitespace()
                        || current == '('
                        || current == ')'
                        || current == '"'
                        || current == '^'
                        || current == '~'
                    {
                        break;
                    }
                    if current == '\\' && i + 1 < chars.len() {
                        text.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    text.push(current);
                    i += 1;
                }
                if !text.is_empty() {
                    if text.eq_ignore_ascii_case("or") {
                        out.push(QueryToken::Or);
                    } else if text.eq_ignore_ascii_case("and") {
                        out.push(QueryToken::And);
                    } else {
                        out.push(QueryToken::Term(text));
                    }
                }
            }
        }
    }
    out
}

struct QueryParser {
    tokens: Vec<QueryToken>,
    pos: usize,
}

impl QueryParser {
    fn peek(&self) -> Option<&QueryToken> {
        self.tokens.get(self.pos)
    }

    fn parse_or(&mut self) -> QueryNode {
        let mut children = vec![self.parse_and()];
        loop {
            match self.peek() {
                None | Some(QueryToken::RParen) => break,
                Some(QueryToken::Or) | Some(QueryToken::And) => {
                    // `parse_and` consumes AND chains; a stray connector is skipped.
                    self.pos += 1;
                }
                Some(_) => children.push(self.parse_and()),
            }
        }
        if children.len() == 1 {
            children.pop().unwrap()
        } else {
            QueryNode::Group {
                or: true,
                children,
            }
        }
    }

    fn parse_and(&mut self) -> QueryNode {
        let mut children = vec![self.parse_atom()];
        while matches!(self.peek(), Some(QueryToken::And)) {
            self.pos += 1;
            children.push(self.parse_atom());
        }
        if children.len() == 1 {
            children.pop().unwrap()
        } else {
            QueryNode::Group {
                or: false,
                children,
            }
        }
    }

    fn parse_atom(&mut self) -> QueryNode {
        let mut node = match self.tokens.get(self.pos).cloned() {
            Some(QueryToken::LParen) => {
                self.pos += 1;
                let inner = self.parse_or();
                if matches!(self.peek(), Some(QueryToken::RParen)) {
                    self.pos += 1;
                }
                inner
            }
            Some(QueryToken::Phrase(text)) => {
                self.pos += 1;
                QueryNode::Phrase {
                    tokens: phrase_tokens(&text),
                    slop: 0,
                }
            }
            Some(QueryToken::Term(text)) => {
                self.pos += 1;
                QueryNode::Term(text)
            }
            Some(QueryToken::RParen) | None => QueryNode::Term(String::new()),
            Some(other) => {
                // Stray boost/slop/connector: skip it to guarantee progress.
                self.pos += 1;
                let _ = other;
                QueryNode::Term(String::new())
            }
        };
        if let Some(QueryToken::Slop(value)) = self.peek().cloned()
            && let QueryNode::Phrase { slop, .. } = &mut node
        {
            *slop = value;
            self.pos += 1;
        }
        if let Some(QueryToken::Boost(weight)) = self.peek().cloned() {
            self.pos += 1;
            node = QueryNode::Boost {
                node: Box::new(node),
                weight,
            };
        }
        node
    }
}

fn phrase_tokens(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|token| {
            token
                .trim_matches(|c: char| !c.is_alphanumeric() && !is_cjk(c))
                .to_lowercase()
        })
        .filter(|token| !token.is_empty())
        .collect()
}

struct FieldIndex {
    boost: f64,
    tokens: Vec<String>,
    lower: String,
}

struct FieldIndexes {
    fields: Vec<FieldIndex>,
}

impl FieldIndexes {
    fn build(specs: &[String], fields: &HashMap<String, String>) -> Self {
        let mut indexed = Vec::new();
        for spec in specs {
            let (name, boost) = match spec.split_once('^') {
                Some((name, boost)) => (name, boost.parse::<f64>().unwrap_or(1.0)),
                None => (spec.as_str(), 1.0),
            };
            let Some(value) = fields.get(name) else {
                continue;
            };
            let text = value.replace(',', " ");
            let lower = text.to_lowercase();
            let tokens: Vec<String> = lower
                .split_whitespace()
                .map(|token| {
                    token
                        .trim_matches(|c: char| !c.is_alphanumeric() && !is_cjk(c))
                        .to_string()
                })
                .filter(|token| !token.is_empty())
                .collect();
            if tokens.is_empty() {
                continue;
            }
            indexed.push(FieldIndex {
                boost,
                tokens,
                lower,
            });
        }
        Self { fields: indexed }
    }

    fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
}

fn token_matches(field_token: &str, term: &str) -> bool {
    if field_token == term {
        return true;
    }
    term.chars().count() >= 2
        && (field_token.contains(term)
            || (term.chars().any(is_cjk) && field_token.contains(term)))
}

fn term_occurrences(field: &FieldIndex, term: &str) -> usize {
    let term = term.trim().to_lowercase();
    if term.is_empty() {
        return 0;
    }
    let parts: Vec<&str> = term.split_whitespace().collect();
    if parts.len() > 1 {
        return usize::from(
            parts
                .iter()
                .all(|part| field.tokens.iter().any(|token| token_matches(token, part))),
        );
    }
    let exact = field
        .tokens
        .iter()
        .filter(|token| token.as_str() == term)
        .count();
    if exact > 0 {
        return exact;
    }
    if term.chars().count() >= 2 && field.lower.contains(&term) {
        return 1;
    }
    0
}

fn phrase_matches(field: &FieldIndex, tokens: &[String], slop: u32) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if tokens.len() == 1 {
        return term_occurrences(field, &tokens[0]) > 0;
    }
    let positions: Vec<Vec<usize>> = tokens
        .iter()
        .map(|token| {
            field
                .tokens
                .iter()
                .enumerate()
                .filter(|(_, field_token)| token_matches(field_token, token))
                .map(|(position, _)| position)
                .collect()
        })
        .collect();
    if positions.iter().any(Vec::is_empty) {
        return false;
    }
    let max_span = (tokens.len() as i64 - 1 + slop as i64).max(0) as usize;
    for &start in &positions[0] {
        let mut previous = start;
        let mut ok = true;
        for candidate_list in &positions[1..] {
            match candidate_list.iter().find(|&&position| position > previous) {
                Some(&next) => previous = next,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && previous.saturating_sub(start) <= max_span {
            return true;
        }
    }
    false
}

fn eval_query_node(node: &QueryNode, fields: &FieldIndexes) -> (bool, f64) {
    match node {
        QueryNode::Term(term) => {
            if term.is_empty() {
                return (false, 0.0);
            }
            let mut hit = false;
            let mut score = 0.0;
            for field in &fields.fields {
                let occurrences = term_occurrences(field, term);
                if occurrences > 0 {
                    hit = true;
                    score += field.boost * occurrences as f64;
                }
            }
            (hit, score)
        }
        QueryNode::Phrase { tokens, slop } => {
            let mut hit = false;
            let mut score = 0.0;
            for field in &fields.fields {
                if phrase_matches(field, tokens, *slop) {
                    hit = true;
                    score += field.boost;
                }
            }
            (hit, score)
        }
        QueryNode::Boost { node, weight } => {
            let (hit, score) = eval_query_node(node, fields);
            (hit, score * *weight)
        }
        QueryNode::Group { or, children } => {
            let mut any = false;
            let mut all = true;
            let mut score = 0.0;
            for child in children {
                let (hit, child_score) = eval_query_node(child, fields);
                any |= hit;
                all &= hit;
                score += child_score;
            }
            if *or { (any, score) } else { (all, score) }
        }
    }
}



// ── Media-aware chunk helpers (rag/nlp/__init__.py:375,409,1201) ──
//
// Ports of the long-tail helpers used by the PDF/DOCX/paper/book/manual
// parsers:
//
//   * `tokenize_table` (nlp/__init__.py:375-406)
//   * `attach_media_context` (nlp/__init__.py:409-704)
//   * `docx_question_level` (nlp/__init__.py:1201-1211)
//
// They reuse the project's `ChunkDoc` / `tokenize_doc` / `add_positions`
// (`crate::naive`), `token_count` (`crate::chunk`) and `BULLET_PATTERN` /
// `anchored` (`crate::paper`). Upstream stores these fields on plain Python
// dicts; the Rust port wraps `ChunkDoc` in `TokenizedMedia`, adding the
// media-only keys (`image`, `text`, `page_number`, `top`, `bottom`, `x0`).

use crate::chunk::token_count;
use crate::naive::{ChunkDoc, add_positions, tokenize_doc};
use crate::paper::{BULLET_PATTERN, anchored};
use std::collections::BTreeMap;

/// A table block in the shape RAGFlow's PDF/DOCX extractors hand to
/// `tokenize_table`: upstream `tbls` is a list of `((img, rows), poss)`.
#[derive(Debug, Clone, Default)]
pub struct TableBlock {
    /// Optional image crop/reference for the table region.
    pub image: Option<String>,
    /// Table body: either a pre-rendered string or a list of row strings.
    pub rows: TableRows,
    /// Position rows `(pn, left, right, top, bottom)` (0-based page; converted
    /// to 1-based page numbers by `add_positions`).
    pub positions: Vec<(f64, f64, f64, f64, f64)>,
}

/// Upstream `rows` accepts either a string or a list of row strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableRows {
    /// Pre-rendered table text (often HTML `<table>...` or markdown).
    Text(String),
    /// Row strings joined with `"; "` (English) or `"； "` (Chinese) in
    /// batches of `batch_size`.
    Rows(Vec<String>),
}

impl Default for TableRows {
    fn default() -> Self {
        TableRows::Text(String::new())
    }
}

impl TableRows {
    /// Build a row-list payload from any string-like iterator.
    pub fn rows<I, S>(rows: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        TableRows::Rows(rows.into_iter().map(Into::into).collect())
    }
}

impl From<&str> for TableRows {
    fn from(value: &str) -> Self {
        TableRows::Text(value.to_string())
    }
}

impl From<String> for TableRows {
    fn from(value: String) -> Self {
        TableRows::Text(value)
    }
}

impl From<Vec<String>> for TableRows {
    fn from(value: Vec<String>) -> Self {
        TableRows::Rows(value)
    }
}

impl From<Vec<&str>> for TableRows {
    fn from(value: Vec<&str>) -> Self {
        TableRows::rows(value)
    }
}

impl<const N: usize> From<[&str; N]> for TableRows {
    fn from(value: [&str; N]) -> Self {
        TableRows::rows(value)
    }
}

impl TableBlock {
    /// Build a block with `rows` and `positions`, no image.
    pub fn new(rows: impl Into<TableRows>, positions: Vec<(f64, f64, f64, f64, f64)>) -> Self {
        Self {
            image: None,
            rows: rows.into(),
            positions,
        }
    }

    /// Attach an image reference (empty strings are treated as absent,
    /// matching Python truthiness for `if img:`).
    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        let image = image.into();
        self.image = (!image.is_empty()).then_some(image);
        self
    }
}

/// Media-aware ES document used by [`tokenize_table`] and
/// [`attach_media_context`]. Wraps [`ChunkDoc`] (keeping the standard ES
/// fields shared with `tokenize_chunks`) and adds the media-only keys that
/// upstream stores on the same dict.
#[derive(Debug, Clone, Default)]
pub struct TokenizedMedia {
    /// Standard tokenized chunk fields (`content_with_weight`, `content_ltks`,
    /// `content_sm_ltks`, `page_num_int`, `position_int`, `top_int`,
    /// `doc_type_kwd`, ...).
    pub doc: ChunkDoc,
    /// Upstream `image` key (truthy when non-empty).
    pub image: Option<String>,
    /// Upstream `text` key. `None` means the chunk carries
    /// `doc.content_with_weight`; `Some` (with an empty
    /// `content_with_weight`) models chunks assembled from raw `text` dicts and
    /// is what `attach_media_context` reads/writes instead of
    /// `content_with_weight`.
    pub text: Option<String>,
    /// Upstream `page_number` fallback when `page_num_int` is absent/empty.
    pub page_number: Option<i64>,
    /// Upstream `top` fallback when `top_int` is absent/empty.
    pub top: Option<f64>,
    /// Upstream `bottom` fallback paired with `top`/`top_int`.
    pub bottom: Option<f64>,
    /// Upstream `x0` fallback for the left edge when `position_int` is absent.
    pub x0: Option<f64>,
}

impl TokenizedMedia {
    /// Wrap an existing tokenized [`ChunkDoc`].
    pub fn new(doc: ChunkDoc) -> Self {
        Self {
            doc,
            ..Default::default()
        }
    }

    /// Build a chunk carrying upstream's raw `text` key instead of
    /// `content_with_weight`.
    pub fn from_text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Default::default()
        }
    }

    /// Set the upstream `image` reference.
    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        let image = image.into();
        self.image = (!image.is_empty()).then_some(image);
        self
    }

    /// Set the upstream `doc_type_kwd` (`"table"`, `"image"`, ...).
    pub fn with_doc_type(mut self, doc_type: impl Into<String>) -> Self {
        self.doc.doc_type_kwd = Some(doc_type.into());
        self
    }

    /// Add positions through [`add_positions`] (page numbers become 1-based).
    pub fn with_positions(mut self, positions: &[(f64, f64, f64, f64, f64)]) -> Self {
        add_positions(&mut self.doc, positions);
        self
    }

    /// `get_text` from upstream: `content_with_weight` when present, else
    /// `text`, else `""`.
    pub fn get_content(&self) -> &str {
        media_get_text(self)
    }
}

/// `tokenize_table` — mirrors nlp/__init__.py:375-406.
///
/// Turns extracted table blocks into ES documents. Empty tables are skipped.
/// String rows are tokenized as-is; row lists are joined in batches of
/// `batch_size` (clamped to at least 1 so a zero batch size cannot loop
/// forever) with `"; "` for English and `"； "` for Chinese. `doc_type_kwd`
/// is `"table"`, except blocks carrying an image whose content has no `<tr>`
/// marker: those become `"image"`. `positions` are converted via
/// [`add_positions`] (0-based page -> 1-based `page_num_int`).
pub fn tokenize_table(
    tbls: &[TableBlock],
    doc: &ChunkDoc,
    eng: bool,
    batch_size: usize,
) -> Vec<TokenizedMedia> {
    let batch_size = batch_size.max(1);
    let separator = if eng { "; " } else { "； " };
    let mut res = Vec::new();
    for block in tbls {
        let image = block
            .image
            .as_deref()
            .filter(|image| !image.is_empty())
            .map(str::to_string);
        match &block.rows {
            TableRows::Text(rows) => {
                if rows.is_empty() {
                    continue;
                }
                let mut d = TokenizedMedia {
                    doc: doc.clone(),
                    image: image.clone(),
                    ..Default::default()
                };
                tokenize_doc(&mut d.doc, rows);
                d.doc.doc_type_kwd = Some("table".to_string());
                if d.image.is_some() && !d.doc.content_with_weight.contains("<tr>") {
                    d.doc.doc_type_kwd = Some("image".to_string());
                }
                if !block.positions.is_empty() {
                    add_positions(&mut d.doc, &block.positions);
                }
                res.push(d);
            }
            TableRows::Rows(rows) => {
                if rows.is_empty() {
                    continue;
                }
                for batch in rows.chunks(batch_size) {
                    let mut d = TokenizedMedia {
                        doc: doc.clone(),
                        image: image.clone(),
                        ..Default::default()
                    };
                    let joined = batch.join(separator);
                    tokenize_doc(&mut d.doc, &joined);
                    d.doc.doc_type_kwd = Some("table".to_string());
                    if d.image.is_some() && !d.doc.content_with_weight.contains("<tr>") {
                        d.doc.doc_type_kwd = Some("image".to_string());
                    }
                    add_positions(&mut d.doc, &block.positions);
                    res.push(d);
                }
            }
        }
    }
    res
}

/// `attach_media_context` — mirrors nlp/__init__.py:409-704.
///
/// Attaches surrounding text-chunk content to media chunks (table/image).
/// Best-effort ordering: if positional info exists on any chunk, chunks are
/// ordered by `(page, top, left, original index)` before collecting context;
/// unpositioned chunks keep their relative order after the positioned ones.
/// Context is selected from the text chunk whose page bounds overlap the
/// media bounds with the closest vertical midpoint; failing that, the nearest
/// text neighbor at the edge of the media page is used. Pre-context is taken
/// from the sentence ending at the text chunk's middle sentence (inclusive),
/// post-context from the following sentences, each capped by the media token
/// budget. Combined content is `prev + self + next` joined with `\n`; tokens
/// are recomputed when the content changed. Chunks are reordered in place
/// when any chunk has positional info.
pub fn attach_media_context(
    chunks: &mut Vec<TokenizedMedia>,
    table_context_size: usize,
    image_context_size: usize,
) {
    if chunks.is_empty() || (table_context_size == 0 && image_context_size == 0) {
        return;
    }

    let mut positioned: Vec<(usize, i64, i64, i64)> = Vec::new();
    let mut unpositioned: Vec<usize> = Vec::new();
    for (idx, ck) in chunks.iter().enumerate() {
        let (pn, top, left) = media_extract_position(ck);
        if let (Some(pn), Some(top)) = (pn, top) {
            positioned.push((idx, pn, top as i64, left.unwrap_or(0.0) as i64));
        } else {
            unpositioned.push(idx);
        }
    }
    let has_positioned = !positioned.is_empty();
    let ordered_indices: Vec<usize> = if has_positioned {
        positioned.sort_by_key(|&(idx, pn, top, left)| (pn, top, left, idx));
        let mut ordered: Vec<usize> = positioned.iter().map(|&(idx, _, _, _)| idx).collect();
        ordered.extend(unpositioned.iter().copied());
        ordered
    } else {
        (0..chunks.len()).collect()
    };

    let mut text_bounds: Vec<(usize, BTreeMap<i64, (f64, f64)>)> = Vec::new();
    for (idx, ck) in chunks.iter().enumerate() {
        if !media_is_text_chunk(ck) {
            continue;
        }
        let bounds = media_bounds_by_page(ck);
        if !bounds.is_empty() {
            text_bounds.push((idx, bounds));
        }
    }

    for &idx in &ordered_indices {
        let is_image = media_is_image_chunk(&chunks[idx]);
        let is_table = media_is_table_chunk(&chunks[idx]);
        let token_budget = if is_image {
            image_context_size
        } else if is_table {
            table_context_size
        } else {
            0
        };
        if token_budget == 0 {
            continue;
        }

        let media_bounds = media_bounds_by_page(&chunks[idx]);
        let mut best_idx: Option<usize> = None;
        let mut best_dist: Option<f64> = None;
        if !media_bounds.is_empty() && !text_bounds.is_empty() {
            for (text_idx, bounds) in &text_bounds {
                for (pn, &(t_top, t_bottom)) in bounds {
                    let Some(&(m_top, m_bottom)) = media_bounds.get(pn) else {
                        continue;
                    };
                    if m_bottom < t_top || m_top > t_bottom {
                        continue;
                    }
                    let m_mid = (m_top + m_bottom) / 2.0;
                    let t_mid = (t_top + t_bottom) / 2.0;
                    let dist = (m_mid - t_mid).abs();
                    if best_dist.map_or(true, |d| dist < d) {
                        best_dist = Some(dist);
                        best_idx = Some(*text_idx);
                    }
                }
            }
        }
        if best_idx.is_none() && !media_bounds.is_empty() {
            let media_page = *media_bounds.keys().next().expect("non-empty bounds");
            let mut page_order: Vec<usize> = Vec::new();
            for &ordered_idx in &ordered_indices {
                let (pn, _, _) = media_extract_position(&chunks[ordered_idx]);
                if pn == Some(media_page) {
                    page_order.push(ordered_idx);
                }
            }
            if let Some(pos) = page_order.iter().position(|&x| x == idx) {
                if pos == 0 {
                    for &neighbor in &page_order[pos + 1..] {
                        if media_is_text_chunk(&chunks[neighbor]) {
                            best_idx = Some(neighbor);
                            break;
                        }
                    }
                } else if pos == page_order.len() - 1 {
                    for &neighbor in page_order[..pos].iter().rev() {
                        if media_is_text_chunk(&chunks[neighbor]) {
                            best_idx = Some(neighbor);
                            break;
                        }
                    }
                }
            }
        }

        let mut prev_ctx = Vec::new();
        let mut next_ctx = Vec::new();
        if let Some(best) = best_idx {
            let base_text = media_get_text(&chunks[best]).to_string();
            let sentences = split_media_sentences(&base_text);
            if !sentences.is_empty() {
                let boundary_idx = find_mid_sentence_index(&sentences);
                let (prev, next) =
                    collect_context_from_sentences(&sentences, boundary_idx, token_budget);
                prev_ctx = prev;
                next_ctx = next;
            }
        }
        if prev_ctx.is_empty() && next_ctx.is_empty() {
            continue;
        }

        let original = media_get_text(&chunks[idx]).to_string();
        let self_text = original.clone();
        let mut pieces = prev_ctx;
        if !self_text.is_empty() {
            pieces.push(self_text);
        }
        pieces.extend(next_ctx);
        let combined = pieces.join("\n");
        media_set_text(&mut chunks[idx], combined.clone());
        if combined != original {
            let ltks = rag_tokenize(&combined);
            chunks[idx].doc.content_ltks =
                ltks.split_whitespace().map(String::from).collect();
            let sm_ltks = rag_fine_grained_tokenize(&ltks);
            chunks[idx].doc.content_sm_ltks =
                sm_ltks.split_whitespace().map(String::from).collect();
        }
    }

    if has_positioned {
        let reordered: Vec<TokenizedMedia> =
            ordered_indices.iter().map(|&i| chunks[i].clone()).collect();
        *chunks = reordered;
    }
}

fn media_get_text(ck: &TokenizedMedia) -> &str {
    if ck.text.is_some() && ck.doc.content_with_weight.is_empty() {
        ck.text.as_deref().unwrap_or("")
    } else {
        &ck.doc.content_with_weight
    }
}

fn media_text_key_mode(ck: &TokenizedMedia) -> bool {
    ck.text.is_some() && ck.doc.content_with_weight.is_empty()
}

fn media_set_text(ck: &mut TokenizedMedia, combined: String) {
    if media_text_key_mode(ck) {
        ck.text = Some(combined);
    } else {
        ck.doc.content_with_weight = combined;
    }
}

fn media_is_image_chunk(ck: &TokenizedMedia) -> bool {
    if ck.doc.doc_type_kwd.as_deref() == Some("image") {
        return true;
    }
    let has_text = !media_get_text(ck).trim().is_empty();
    ck.image.as_deref().is_some_and(|image| !image.is_empty()) && !has_text
}

fn media_is_table_chunk(ck: &TokenizedMedia) -> bool {
    ck.doc.doc_type_kwd.as_deref() == Some("table")
}

fn media_is_text_chunk(ck: &TokenizedMedia) -> bool {
    !media_is_image_chunk(ck) && !media_is_table_chunk(ck)
}

fn split_media_sentences(text: &str) -> Vec<String> {
    const DELIMITERS: &[char] = &[
        '.', '。', '！', '？', '!', '?', '；', ';', '：', ':', '\n',
    ];
    let mut sentences = Vec::new();
    let mut buf = String::new();
    for ch in text.chars() {
        buf.push(ch);
        if DELIMITERS.contains(&ch) {
            sentences.push(std::mem::take(&mut buf));
        }
    }
    if !buf.is_empty() {
        sentences.push(buf);
    }
    sentences
}

fn trim_media_to_tokens(text: &str, token_budget: usize, from_tail: bool) -> String {
    if token_budget == 0 || text.is_empty() {
        return String::new();
    }
    let sentences = split_media_sentences(text);
    if sentences.is_empty() {
        return String::new();
    }
    let mut collected: Vec<String> = Vec::new();
    let mut remaining = token_budget;
    let seq: Vec<&String> = if from_tail {
        sentences.iter().rev().collect()
    } else {
        sentences.iter().collect()
    };
    for s in seq {
        let tks = token_count(s);
        if tks == 0 {
            continue;
        }
        if tks > remaining {
            collected.push(s.clone());
            break;
        }
        collected.push(s.clone());
        remaining -= tks;
    }
    if from_tail {
        collected.reverse();
    }
    collected.join("")
}

fn find_mid_sentence_index(sentences: &[String]) -> usize {
    if sentences.is_empty() {
        return 0;
    }
    let total: usize = sentences.iter().map(|s| token_count(s)).sum();
    if total == 0 {
        return sentences.len() / 2;
    }
    let target = total as f64 / 2.0;
    let mut best_idx = 0usize;
    let mut best_diff: Option<f64> = None;
    let mut cum = 0usize;
    for (i, s) in sentences.iter().enumerate() {
        cum += token_count(s);
        let diff = (cum as f64 - target).abs();
        if best_diff.map_or(true, |d| diff < d) {
            best_diff = Some(diff);
            best_idx = i;
        }
    }
    best_idx
}

fn collect_context_from_sentences(
    sentences: &[String],
    boundary_idx: usize,
    token_budget: usize,
) -> (Vec<String>, Vec<String>) {
    if sentences.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let boundary_idx = boundary_idx.min(sentences.len() - 1);

    let mut prev_ctx = Vec::new();
    let mut remaining_prev = token_budget;
    for s in sentences[..=boundary_idx].iter().rev() {
        if remaining_prev == 0 {
            break;
        }
        let mut tks = token_count(s);
        if tks == 0 {
            continue;
        }
        let mut piece = s.clone();
        if tks > remaining_prev {
            piece = trim_media_to_tokens(s, remaining_prev, true);
            tks = token_count(&piece);
        }
        prev_ctx.push(piece);
        remaining_prev = remaining_prev.saturating_sub(tks);
    }
    prev_ctx.reverse();

    let mut next_ctx = Vec::new();
    let mut remaining_next = token_budget;
    for s in &sentences[boundary_idx + 1..] {
        if remaining_next == 0 {
            break;
        }
        let mut tks = token_count(s);
        if tks == 0 {
            continue;
        }
        let mut piece = s.clone();
        if tks > remaining_next {
            piece = trim_media_to_tokens(s, remaining_next, false);
            tks = token_count(&piece);
        }
        next_ctx.push(piece);
        remaining_next = remaining_next.saturating_sub(tks);
    }
    (prev_ctx, next_ctx)
}

fn media_bounds_by_page(ck: &TokenizedMedia) -> BTreeMap<i64, (f64, f64)> {
    let mut bounds = BTreeMap::new();
    if let Some(positions) = ck.doc.position_int.as_ref().filter(|v| !v.is_empty()) {
        for &(pn, _left, _right, top, bottom) in positions {
            let mut top_val = top as f64;
            let mut bottom_val = bottom as f64;
            if bottom_val < top_val {
                std::mem::swap(&mut top_val, &mut bottom_val);
            }
            bounds
                .entry(pn)
                .and_modify(|bounds: &mut (f64, f64)| {
                    bounds.0 = bounds.0.min(top_val);
                    bounds.1 = bounds.1.max(bottom_val);
                })
                .or_insert((top_val, bottom_val));
        }
        return bounds;
    }
    let pn = ck
        .doc
        .page_num_int
        .as_ref()
        .filter(|v| !v.is_empty())
        .and_then(|v| v.first().copied())
        .or(ck.page_number);
    let Some(pn) = pn else {
        return bounds;
    };
    let top = ck
        .doc
        .top_int
        .as_ref()
        .filter(|v| !v.is_empty())
        .and_then(|v| v.first().copied())
        .map(|t| t as f64)
        .or(ck.top);
    let Some(top) = top else {
        return bounds;
    };
    let mut top_val = top;
    let mut bottom_val = ck.bottom.unwrap_or(top_val);
    if bottom_val < top_val {
        std::mem::swap(&mut top_val, &mut bottom_val);
    }
    bounds.insert(pn, (top_val, bottom_val));
    bounds
}

fn media_extract_position(ck: &TokenizedMedia) -> (Option<i64>, Option<f64>, Option<f64>) {
    let pn = ck
        .doc
        .page_num_int
        .as_ref()
        .filter(|v| !v.is_empty())
        .and_then(|v| v.first().copied())
        .or(ck.page_number);
    let top = ck
        .doc
        .top_int
        .as_ref()
        .filter(|v| !v.is_empty())
        .and_then(|v| v.first().copied())
        .map(|t| t as f64)
        .or(ck.top);
    let left = ck
        .doc
        .position_int
        .as_ref()
        .filter(|v| !v.is_empty())
        .and_then(|v| v.first())
        .map(|p| p.1 as f64)
        .or(ck.x0);
    (pn, top, left)
}

/// `docx_question_level` — mirrors nlp/__init__.py:1201-1211.
///
/// Normalizes U+3000 to spaces and trims the paragraph text, then returns
/// `(level, normalized_text)`. Heading styles return the trailing integer of
/// the style name (`"Heading 2"` -> 2; for interoperability with RayRAG's
/// DOCX parser, `"heading 2"`, `"Heading2"` and `"标题 2"` are accepted as
/// well). Otherwise, when `bull >= 0`, `txt` is matched against
/// `BULLET_PATTERN[bull]` with `re.match` semantics: the first matching
/// pattern returns `j + 1`, and no match returns `family_len + 1`. `bull < 0`
/// returns `(0, txt)` (not a question). Out-of-range `bull` and malformed
/// heading style names return `(0, txt)` instead of raising like upstream.
pub fn docx_question_level(
    text: &str,
    style_name: Option<&str>,
    bull: i64,
) -> (usize, String) {
    let txt = text.replace('\u{3000}', " ").trim().to_string();
    if let Some(style) = style_name.filter(|style| !style.is_empty()) {
        if let Some(level) = heading_style_level(style) {
            return (level, txt);
        }
        if is_heading_style(style) {
            return (0, txt);
        }
    }
    if bull < 0 {
        return (0, txt);
    }
    let Ok(idx) = usize::try_from(bull) else {
        return (0, txt);
    };
    let Some(family) = BULLET_PATTERN.get(idx) else {
        return (0, txt);
    };
    for (j, title) in family.iter().enumerate() {
        if anchored(title).is_match(&txt) {
            return (j + 1, txt);
        }
    }
    (family.len() + 1, txt)
}

fn is_heading_style(style: &str) -> bool {
    style.starts_with("Heading")
        || style.starts_with("标题")
        || (style.len() >= 7
            && style.is_char_boundary(7)
            && style.as_bytes()[..7].eq_ignore_ascii_case(b"heading"))
}

fn heading_style_level(style: &str) -> Option<usize> {
    let rest = if style.starts_with("Heading") {
        &style[7..]
    } else if style.len() >= 7
        && style.is_char_boundary(7)
        && style.as_bytes()[..7].eq_ignore_ascii_case(b"heading")
    {
        &style[7..]
    } else if let Some(rest) = style.strip_prefix("标题") {
        rest
    } else {
        return None;
    };
    let token = rest.split_whitespace().last()?;
    token.parse::<usize>().ok()
}


