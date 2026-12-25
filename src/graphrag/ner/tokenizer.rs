//! Local rule tokenizer, POS tagger and lightweight dependency parser.

use super::lexicon::*;
use super::{Entity, TokenInfo};

fn is_punct_char(c: char) -> bool {
    matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '“' | '”' | '‘' | '’' | '…' | '—' | '–' | '-' | '/' | '\\' | '|' | '@' | '#' | '^' | '&' | '*' | '+' | '=' | '<' | '>' | '~' | '`' | '，' | '。' | '；' | '：' | '！' | '？' | '、' | '（' | '）' | '《' | '》' | '【' | '】' | '「' | '」' | '『' | '』' | '·')
}

fn is_symbol_char(c: char) -> bool {
    matches!(c, '$' | '¥' | '￥' | '€' | '£' | '%' | '％')
}

fn push_token(tokens: &mut Vec<TokenInfo>, text: &str, start: usize, end: usize, pos: &str, tag: &str, lemma: &str) {
    tokens.push(TokenInfo {
        text: text.to_string(),
        tag: tag.to_string(),
        dep: String::new(),
        head: None,
        index: tokens.len(),
        lemma: lemma.to_string(),
        pos: pos.to_string(),
        start_char: start,
        end_char: end,
    });
}

fn segment_cjk_run(text: &str, start: usize, end: usize, tokens: &mut Vec<TokenInfo>) {
    let chars: Vec<(usize, char)> = text[start..end].char_indices().map(|(i, c)| (start + i, c)).collect();
    let max_chars = zh_max_word_chars();
    let mut p = 0usize;
    while p < chars.len() {
        let mut matched = false;
        let max_l = max_chars.min(chars.len() - p);
        for l in (2..=max_l).rev() {
            let s = chars[p].0;
            let last = chars[p + l - 1].0;
            let e = last + chars[p + l - 1].1.len_utf8();
            let piece = &text[s..e];
            if let Some(word) = zh_word(piece) {
                push_token(tokens, piece, s, e, word.pos, word.tag, word.lemma);
                p += l;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        let (byte, c) = chars[p];
        let e = byte + c.len_utf8();
        let piece = &text[byte..e];
        if c.is_ascii_digit() {
            push_token(tokens, piece, byte, e, "NUM", "CD", piece);
        } else if "零〇一二三四五六七八九十百千万亿".contains(c) {
            push_token(tokens, piece, byte, e, "NUM", "CD", piece);
        } else if c == 'と' || c == 'や' {
            push_token(tokens, piece, byte, e, "CCONJ", "CC", piece);
        } else if c == 'を' || c == 'に' || c == 'で' || c == 'へ' || c == 'は' || c == 'が' || c == 'の' {
            push_token(tokens, piece, byte, e, "ADP", "IN", piece);
        } else {
            push_token(tokens, piece, byte, e, "NOUN", "NN", piece);
        }
        p += 1;
    }
}

fn split_contraction(word: &str, start: usize) -> Option<(Vec<(String, usize, usize)>, )> {
    let _ = (word, start);
    None
}

/// Tokenize English/multilingual text and segmented CJK runs, assigning POS.
pub fn tokenize(text: &str, language: &str) -> Vec<TokenInfo> {
    let mut tokens: Vec<TokenInfo> = Vec::new();
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("valid char boundary");
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if is_cjk(ch) {
            let start = i;
            let mut j = i;
            while j < text.len() {
                let c = text[j..].chars().next().expect("char");
                if is_cjk(c) { j += c.len_utf8(); } else { break; }
            }
            segment_cjk_run(text, start, j, &mut tokens);
            i = j;
            continue;
        }
        if is_symbol_char(ch) {
            let e = i + ch.len_utf8();
            push_token(&mut tokens, &text[i..e], i, e, "SYM", "SYM", &text[i..e]);
            i = e;
            continue;
        }
        if is_punct_char(ch) {
            let e = i + ch.len_utf8();
            push_token(&mut tokens, &text[i..e], i, e, "PUNCT", &text[i..e], &text[i..e]);
            i = e;
            continue;
        }
        if ch.is_alphanumeric() || ch == '_' {
            let start = i;
            let mut j = i;
            while j < text.len() {
                let c = text[j..].chars().next().expect("char");
                if c.is_alphanumeric() || c == '_' {
                    j += c.len_utf8();
                } else if (c == '\'' || c == '-') && j + 1 < text.len() {
                    let next = text[j + c.len_utf8()..].chars().next().expect("char");
                    if next.is_alphanumeric() { j += c.len_utf8(); } else { break; }
                } else if c == '.' && j + 1 < text.len() {
                    let next = text[j + 1..].chars().next().expect("char");
                    let prefix = &text[start..j];
                    if next.is_ascii_digit() && prefix.chars().all(|x| x.is_ascii_digit()) {
                        j += 1;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            let word = &text[start..j];
            let lower = word.to_lowercase();
            let has_apostrophe = word.contains('\'');
            if has_apostrophe {
                let apos = word.rfind('\'').expect("apostrophe");
                let base_end = start + apos;
                let suffix = &word[apos..];
                let suffix_lower = suffix.to_lowercase();
                let split_suffixes = ["'s", "'re", "'ll", "'ve", "'d", "n't"];
                if apos > 0 && split_suffixes.contains(&suffix_lower.as_str()) {
                    let base = &text[start..base_end];
                    let base_lower = base.to_lowercase();
                    let (pos, tag, lemma) = if base_lower == "ca" || base_lower == "wo" || base_lower == "ai" {
                        ("AUX", "MD", base_lower.as_str())
                    } else {
                        ("NOUN", "NN", base_lower.as_str())
                    };
                    push_token(&mut tokens, base, start, base_end, pos, tag, lemma);
                    let suffix_start = base_end;
                    for c in suffix.chars() {
                        let e = suffix_start + c.len_utf8();
                        push_token(&mut tokens, &text[suffix_start..e], suffix_start, e, "PART", "RP", &suffix_lower);
                        break;
                    }
                    // preserve the full suffix as one token to keep offsets contiguous with raw text
                    tokens.pop();
                    push_token(&mut tokens, suffix, suffix_start, j, "PART", "RP", &suffix_lower);
                    i = j;
                    continue;
                }
            }
            if is_numeric_token(word) {
                push_token(&mut tokens, word, start, j, "NUM", "CD", &lower);
            } else if word.chars().all(|c| !c.is_ascii()) && word.chars().any(is_cjk) {
                push_token(&mut tokens, word, start, j, "NOUN", "NN", &lower);
            } else {
                let (pos, tag, lemma) = tag_english_word(word, &lower, &tokens);
                push_token(&mut tokens, word, start, j, pos, tag, &lemma);
            }
            i = j;
            continue;
        }
        let e = i + ch.len_utf8();
        push_token(&mut tokens, &text[i..e], i, e, "X", "X", &text[i..e]);
        i = e;
    }
    finalize_tagging(&mut tokens, text, language);
    tokens
}

fn is_numeric_token(word: &str) -> bool {
    word.chars().any(|c| c.is_ascii_digit())
        && word.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',' || c == '%')
}

const EN_NUMBER_WORDS: &[&str] = &["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "twenty", "thirty", "hundred", "thousand", "million", "billion", "trillion"];

fn tag_english_word<'a>(word: &'a str, lower: &str, prev: &[TokenInfo]) -> (&'static str, &'static str, String) {
    if en_det(lower) { return ("DET", "DT", lower.to_string()); }
    if en_pron(lower) { return ("PRON", "PRP", lower.to_string()); }
    if en_adp(lower) { return ("ADP", "IN", lower.to_string()); }
    if en_cconj(lower) { return ("CCONJ", "CC", lower.to_string()); }
    if en_sconj(lower) { return ("SCONJ", "IN", lower.to_string()); }
    if en_aux(lower) {
        let lemma = if matches!(lower, "am" | "is" | "are" | "was" | "were" | "been" | "being") {
            "be"
        } else if matches!(lower, "have" | "has" | "had" | "having") {
            "have"
        } else if matches!(lower, "do" | "does" | "did") {
            "do"
        } else {
            lower
        };
        return ("AUX", if lower == "was" || lower == "were" || lower == "been" { "VBN" } else { "VBZ" }, lemma.to_string());
    }
    if en_part(lower) { return ("PART", "RP", lower.to_string()); }
    if en_adv(lower) { return ("ADV", "RB", lower.to_string()); }
    if let Some((tag, lemma)) = en_verb_form(lower) {
        return ("VERB", tag, lemma.to_string());
    }
    if EN_NUMBER_WORDS.contains(&lower) { return ("NUM", "CD", lower.to_string()); }
    if en_adj_word(lower) { return ("ADJ", "JJ", lower.to_string()); }
    if lower.len() > 4 && lower.ends_with("ing") {
        let lemma = lower.trim_end_matches("ing").to_string();
        return ("VERB", "VBG", lemma);
    }
    if lower.len() > 4 && lower.ends_with("ed") {
        let lemma = lower.trim_end_matches("ed").to_string();
        return ("VERB", "VBD", lemma);
    }
    let first = word.chars().next().unwrap_or('a');
    let is_cap = first.is_uppercase();
    if is_cap {
        if lower == "may" {
            let next_num = prev.last().is_some_and(|p| p.pos == "NUM");
            let _ = next_num;
        }
        return ("PROPN", "NNP", lower.to_string());
    }
    if lower.ends_with("tion") || lower.ends_with("ment") || lower.ends_with("ness") || lower.ends_with("ity") || lower.ends_with("ance") || lower.ends_with("ence") || lower.ends_with("ship") || lower.ends_with("hood") || lower.ends_with("ism") || lower.ends_with("ist") {
        return ("NOUN", "NN", lower.to_string());
    }
    ("NOUN", "NN", lower.to_string())
}

fn finalize_tagging(tokens: &mut [TokenInfo], _text: &str, _language: &str) {
    let may_as_month: Vec<bool> = tokens.iter().enumerate().map(|(idx, t)| {
        t.text == "May" && tokens.get(idx + 1).is_some_and(|n| n.pos == "NUM" || n.text == "May")
    }).collect();
    for (idx, t) in tokens.iter_mut().enumerate() {
        t.index = idx;
        if t.text.is_empty() {
            continue;
        }
        let has_cjk = t.text.chars().any(is_cjk);
        if has_cjk {
            if t.pos.is_empty() {
                if let Some(word) = zh_word(&t.text) {
                    t.pos = word.pos.to_string();
                    t.tag = word.tag.to_string();
                    t.lemma = word.lemma.to_string();
                } else if "零〇一二三四五六七八九十百千万亿".contains(t.text.chars().next().unwrap_or('x')) {
                    t.pos = "NUM".to_string();
                    t.tag = "CD".to_string();
                    t.lemma = t.text.clone();
                } else {
                    t.pos = "NOUN".to_string();
                    t.tag = "NN".to_string();
                    t.lemma = t.text.clone();
                }
            }
            continue;
        }
        if t.text == "May" {
            // month names before a day/year are proper nouns, otherwise modal verb
            if may_as_month.get(idx).copied().unwrap_or(false) {
                t.pos = "PROPN".to_string();
                t.tag = "NNP".to_string();
                t.lemma = "may".to_string();
            } else {
                t.pos = "AUX".to_string();
                t.tag = "MD".to_string();
                t.lemma = "may".to_string();
            }
        }
    }
}

/// Upgrade POS of tokens covered by extracted entities (PROPN / NUM).
pub fn annotate_entities_pos(tokens: &mut [TokenInfo], entities: &[Entity]) {
    for e in entities {
        let numeric_label = matches!(e.label.as_str(), "DATE" | "TIME" | "MONEY" | "PERCENT" | "QUANTITY" | "CARDINAL" | "ORDINAL");
        for t in tokens.iter_mut() {
            if t.start_char >= e.start_char && t.end_char <= e.end_char {
                if t.pos == "SYM" || t.pos == "PUNCT" {
                    continue;
                }
                if numeric_label {
                    t.pos = "NUM".to_string();
                    t.tag = "CD".to_string();
                } else {
                    t.pos = "PROPN".to_string();
                    t.tag = "NNP".to_string();
                    if t.text.is_ascii() {
                        t.lemma = t.text.to_lowercase();
                    }
                }
            }
        }
    }
}

fn is_sentence_ender(text: &str) -> bool {
    matches!(text, "." | "!" | "?" | ";" | "。" | "！" | "？" | "；")
}

/// Byte ranges of sentences (punctuation stays inside its sentence).
pub fn sentence_ranges(text: &str, tokens: &[TokenInfo], entities: &[Entity]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if tokens.is_empty() {
        return out;
    }
    let mut start_idx = 0usize;
    for i in 0..tokens.len() {
        if i > start_idx {
            let gap = &text[tokens[i - 1].end_char..tokens[i].start_char];
            if gap.contains('\n') {
                out.push((tokens[start_idx].start_char, tokens[i - 1].end_char));
                start_idx = i;
            }
        }
        let t = &tokens[i];
        if is_sentence_ender(&t.text) {
            let inside_entity = entities.iter().any(|e| t.start_char >= e.start_char && t.start_char < e.end_char);
            if !inside_entity {
                out.push((tokens[start_idx].start_char, t.end_char));
                start_idx = i + 1;
            }
        }
    }
    if start_idx < tokens.len() {
        out.push((tokens[start_idx].start_char, tokens[tokens.len() - 1].end_char));
    }
    out
}

fn token_ranges_to_clauses(tokens: &[TokenInfo], start: usize, end: usize, language: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut c_start = start;
    let mut i = start;
    while i < end {
        let txt = tokens[i].text.as_str();
        let is_comma = txt == "," || txt == "，";
        if is_comma && i > c_start && i + 1 < end {
            let right_has_verb = tokens[i + 1..end].iter().any(|t| t.pos == "VERB" || t.pos == "AUX");
            let left_has_verb = tokens[c_start..i].iter().any(|t| t.pos == "VERB" || t.pos == "AUX");
            let should_split = if language == "zh" || txt == "，" {
                right_has_verb
            } else {
                left_has_verb && right_has_verb
            };
            if should_split {
                out.push((c_start, i));
                c_start = i + 1;
            }
        }
        if txt == ";" || txt == "；" {
            if i > c_start { out.push((c_start, i)); }
            c_start = i + 1;
        }
        i += 1;
    }
    if c_start < end {
        out.push((c_start, end));
    }
    if out.is_empty() { out.push((start, end)); }
    out
}

#[derive(Debug, Clone, Copy)]
struct Chunk {
    start: usize,
    end: usize,
    head: usize,
}

fn is_nominal_pos(pos: &str) -> bool {
    matches!(pos, "NOUN" | "PROPN" | "PRON" | "NUM" | "DET" | "ADJ")
}

fn is_verb_like(t: &TokenInfo) -> bool {
    (t.pos == "VERB" || t.pos == "AUX")
}

fn build_chunks(tokens: &mut [TokenInfo], start: usize, end: usize) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    let mut i = start;
    while i < end {
        if !is_nominal_pos(&tokens[i].pos) {
            i += 1;
            continue;
        }
        let c_start = i;
        let mut j = i;
        while j < end && is_nominal_pos(&tokens[j].pos) {
            j += 1;
        }
        let mut head = None;
        for k in (c_start..j).rev() {
            if matches!(tokens[k].pos.as_str(), "NOUN" | "PROPN" | "PRON") {
                head = Some(k);
                break;
            }
        }
        let head = head.or_else(|| (c_start..j).rev().find(|&k| tokens[k].pos == "NUM"));
        if let Some(head) = head {
            for k in c_start..j {
                if k == head { continue; }
                let dep = match tokens[k].pos.as_str() {
                    "DET" => "det",
                    "NUM" => "nummod",
                    "ADJ" => "amod",
                    "PART" if tokens[k].text == "'s" => "poss",
                    "PART" => "dep",
                    "NOUN" | "PROPN" | "PRON" => "compound",
                    _ => "dep",
                };
                tokens[k].dep = dep.to_string();
                tokens[k].head = Some(head);
            }
            chunks.push(Chunk { start: c_start, end: j, head });
            i = j;
        } else {
            i += 1;
        }
    }
    chunks
}

fn chunk_entity_span(chunk: &Chunk, tokens: &[TokenInfo], entities: &[Entity], labels: &[&str]) -> bool {
    let start = tokens[chunk.head].start_char;
    let end = tokens[chunk.end - 1].end_char.max(tokens[chunk.head].end_char);
    let lo = tokens[chunk.start].start_char.min(start);
    entities.iter().any(|e| labels.contains(&e.label.as_str()) && e.start_char < end && e.end_char > lo)
}

fn adjust_participial_adjectives(tokens: &mut [TokenInfo]) {
    for i in 0..tokens.len() {
        if tokens[i].pos == "VERB" && (tokens[i].tag == "VBG" || tokens[i].tag == "VBN") {
            let prev_aux = i > 0 && tokens[i - 1].pos == "AUX";
            let prev_det_adj = i > 0 && (tokens[i - 1].pos == "DET" || tokens[i - 1].pos == "ADJ");
            let next_nominal = i + 1 < tokens.len() && matches!(tokens[i + 1].pos.as_str(), "NOUN" | "PROPN");
            if !prev_aux && (prev_det_adj || next_nominal) {
                tokens[i].pos = "ADJ".to_string();
                tokens[i].tag = "JJ".to_string();
            }
        }
    }
}

fn pick_root(tokens: &[TokenInfo], start: usize, end: usize) -> Option<usize> {
    let mut finite_lexical = None;
    let mut any_lexical = None;
    let mut aux_be = None;
    let mut any_aux = None;
    for i in start..end {
        let t = &tokens[i];
        if t.pos == "VERB" {
            if any_lexical.is_none() { any_lexical = Some(i); }
            if t.tag != "VBG" && t.tag != "VBN" && finite_lexical.is_none() {
                let infinitive = i > start && tokens[i - 1].text == "to";
                if !infinitive { finite_lexical = Some(i); }
            }
        } else if t.pos == "AUX" {
            if any_aux.is_none() { any_aux = Some(i); }
            if is_be_lemma(&t.lemma, "en") && aux_be.is_none() { aux_be = Some(i); }
        }
    }
    finite_lexical.or(any_lexical).or(aux_be).or(any_aux)
}

fn assign_verb_children(tokens: &mut [TokenInfo], start: usize, end: usize, root: usize, language: &str) {
    // passive-like verbs: aux be + past/participle or passive agent marker
    let mut passive = vec![false; tokens.len()];
    for i in start..end {
        if tokens[i].pos != "VERB" { continue; }
        let has_be_aux = (start..i).rev().take(3).any(|k| tokens[k].pos == "AUX" && (is_be_lemma(&tokens[k].lemma, language) || tokens[k].text.to_lowercase() == "was" || tokens[k].text.to_lowercase() == "were"));
        let has_agent = (start..end).any(|k| tokens[k].pos == "ADP" && is_agent_marker(&tokens[k].text, language));
        let ends_ed = tokens[i].text.to_lowercase().ends_with("ed") || matches!(tokens[i].lemma.as_str(), "bear" | "write" | "make" | "build" | "sell" | "lead" | "run" | "set");
        let zh_ja_agent = (language == "zh" || language == "ja") && has_agent;
        passive[i] = (has_be_aux && (ends_ed || has_agent)) || zh_ja_agent;
    }
    for i in start..end {
        if tokens[i].pos != "VERB" || i == root { continue; }
        let between = &tokens[root.min(i)..root.max(i)];
        let coordinated = between.iter().any(|t| t.pos == "CCONJ" && matches!(t.text.as_str(), "and" | "but" | "or" | "而" | "并" | "且" | "以及" | "与" | "和" | "及"));
        if coordinated {
            tokens[i].dep = "conj".to_string();
            tokens[i].head = Some(root);
        } else {
            tokens[i].dep = "xcomp".to_string();
            tokens[i].head = Some(root);
        }
    }
    // auxiliaries attach to the nearest lexical verb
    for i in start..end {
        if tokens[i].pos != "AUX" || i == root { continue; }
        let target = (i + 1..end)
            .find(|&k| tokens[k].pos == "VERB")
            .or_else(|| (start..i).rev().find(|&k| tokens[k].pos == "VERB"));
        if let Some(target) = target {
            let dep = if passive.get(target).copied().unwrap_or(false) { "auxpass" } else { "aux" };
            tokens[i].dep = dep.to_string();
            tokens[i].head = Some(target);
        } else if let Some(root) = Some(root) {
            tokens[i].dep = "aux".to_string();
            tokens[i].head = Some(root);
        }
    }
    // negation tokens attach to nearest verb (prefer lexical over aux)
    for i in start..end {
        if tokens[i].dep == "neg" { continue; }
        let text = tokens[i].text.as_str();
        if !is_negation_token(text) && !(tokens[i].pos == "PART" && matches!(text, "not" | "n't" | "不" | "没" | "未")) { continue; }
        if tokens[i].pos == "ADP" { continue; }
        let mut best: Option<(usize, usize)> = None;
        for k in start..end {
            if tokens[k].pos == "VERB" || tokens[k].pos == "AUX" {
                let dist = if k > i { k - i } else { i - k };
                let rank = if tokens[k].pos == "VERB" { 0 } else { 1 };
                let score = dist * 2 + rank;
                if best.map(|(sc, _)| score < sc).unwrap_or(true) {
                    best = Some((score, k));
                }
            }
        }
        if let Some((_, verb)) = best {
            tokens[i].dep = "neg".to_string();
            tokens[i].head = Some(verb);
        }
    }
    let _ = passive;
}

fn parse_clause(text: &str, tokens: &mut [TokenInfo], entities: &[Entity], language: &str, start: usize, end: usize, prev_root: Option<usize>) -> Option<usize> {
    if start >= end { return None; }
    let chunks = build_chunks(tokens, start, end);
    let root = pick_root(tokens, start, end);
    // attach prepositions / agent markers before subject selection so pobj chunks are excluded
    let mut used_chunks: Vec<bool> = vec![false; chunks.len()];
    let mut verb_passive: Vec<bool> = vec![false; tokens.len()];
    if let Some(root) = root {
        for i in start..end {
            if tokens[i].pos != "VERB" { continue; }
            let has_be_aux = (start..i).rev().take(3).any(|k| tokens[k].pos == "AUX" && (is_be_lemma(&tokens[k].lemma, language) || matches!(tokens[k].text.to_lowercase().as_str(), "was" | "were" | "is" | "are" | "been")));
            let has_agent = (start..end).any(|k| tokens[k].pos == "ADP" && is_agent_marker(&tokens[k].text, language));
            let ends_ed = tokens[i].text.to_lowercase().ends_with("ed") || matches!(tokens[i].lemma.as_str(), "bear" | "write" | "make" | "build" | "sell" | "lead" | "run" | "set");
            raw_passive(tokens, i, language, has_be_aux, has_agent, ends_ed, &mut verb_passive);
        }
    }
    for i in start..end {
        if tokens[i].pos != "ADP" { continue; }
        let raw_text = tokens[i].text.clone();
        let lower = raw_text.to_lowercase();
        let agent_marker = is_agent_marker(&raw_text, language);
        // find chunk immediately after prep
        let next_chunk = chunks.iter().enumerate().find(|(ci, c)| {
            !used_chunks[*ci] && c.start >= i + 1 && c.start <= i + 3
        }).map(|(ci, c)| (ci, *c));
        let next_chunk_is_nominal = next_chunk.is_some();
        let agent_np = next_chunk.is_some_and(|(_, c)| chunk_entity_span(&c, tokens, entities, &["PERSON", "ORG", "GPE", "LOC"]));
        let target_verb = (start..i).rev().find(|&k| is_verb_like(&tokens[k]) && tokens[k].pos == "VERB")
            .or_else(|| (i + 1..end).find(|&k| tokens[k].pos == "VERB"))
            .or_else(|| (start..i).rev().find(|&k| is_verb_like(&tokens[k])))
            .or_else(|| (i + 1..end).find(|&k| is_verb_like(&tokens[k])));
        let target_is_passive = target_verb.map(|v| verb_passive[v]).unwrap_or(false);
        let agent = agent_marker && next_chunk_is_nominal && (target_is_passive || language == "zh" || language == "ja") && agent_np;
        let target_head = if lower == "of" || raw_text == "的" {
            let prev_nom = (start..i).rev().find(|&k| matches!(tokens[k].pos.as_str(), "NOUN" | "PROPN" | "PRON"));
            prev_nom.or(target_verb)
        } else {
            target_verb
        };
        if let Some(target) = target_head {
            tokens[i].dep = if agent { "agent" } else { "prep" }.to_string();
            tokens[i].head = Some(target);
            if let Some((ci, c)) = next_chunk {
                tokens[c.head].dep = "pobj".to_string();
                tokens[c.head].head = Some(i);
                used_chunks[ci] = true;
                let _ = text;
            }
        }
    }
    let Some(root) = root else {
        // no verb: still finalize NP deps and return
        for t in tokens[start..end].iter_mut() {
            if t.dep.is_empty() && t.pos == "PUNCT" { t.dep = "punct".to_string(); }
        }
        return None;
    };
    tokens[root].head = None;
    tokens[root].dep = if prev_root.is_some() { "conj".to_string() } else { "ROOT".to_string() };
    if let Some(prev) = prev_root { tokens[root].head = Some(prev); }
    assign_verb_children(tokens, start, end, root, language);
    // secondary verbs may need subject/object chunks too
    let mut clause_roots = vec![root];
    for i in start..end {
        if i != root && tokens[i].pos == "VERB" && tokens[i].dep == "conj" { clause_roots.push(i); }
    }
    for &verb in &clause_roots {
        let is_root = verb == root;
        let copula = tokens[verb].pos == "AUX" || (tokens[verb].pos == "VERB" && (is_be_lemma(&tokens[verb].lemma, language) || tokens[verb].lemma == "be"));
        let mut subject_set = false;
        if is_root {
            let subject_chunk = chunks.iter().enumerate().rev().find(|(ci, c)| {
                !used_chunks[*ci] && c.head < verb && tokens[c.head].dep.is_empty()
            });
            if let Some((ci, c)) = subject_chunk {
                let dep = if verb_passive[verb] { "nsubjpass" } else { "nsubj" };
                tokens[c.head].dep = dep.to_string();
                tokens[c.head].head = Some(verb);
                used_chunks[ci] = true;
                subject_set = true;
            }
        } else {
            let subject_chunk = chunks.iter().enumerate().rev().find(|(ci, c)| {
                !used_chunks[*ci] && c.head < verb && c.head > root && tokens[c.head].dep.is_empty()
            });
            if let Some((ci, c)) = subject_chunk {
                let dep = if verb_passive[verb] { "nsubjpass" } else { "nsubj" };
                tokens[c.head].dep = dep.to_string();
                tokens[c.head].head = Some(verb);
                used_chunks[ci] = true;
                subject_set = true;
            }
        }
        let _ = subject_set;
        if copula {
            // predicate nominative/adjective after the copula becomes attr
            let pred_chunk = chunks.iter().enumerate().find(|(ci, c)| {
                !used_chunks[*ci] && c.start > verb && tokens[c.head].dep.is_empty()
            });
            if let Some((ci, c)) = pred_chunk {
                tokens[c.head].dep = "attr".to_string();
                tokens[c.head].head = Some(verb);
                used_chunks[ci] = true;
            } else if verb + 1 < end && tokens[verb + 1].pos == "ADJ" && tokens[verb + 1].dep.is_empty() {
                tokens[verb + 1].dep = "attr".to_string();
                tokens[verb + 1].head = Some(verb);
            }
        } else {
            let object_chunk = chunks.iter().enumerate().find(|(ci, c)| {
                !used_chunks[*ci] && c.start > verb && tokens[c.head].dep.is_empty()
                    && !(verb + 1 < end && matches!(tokens[verb + 1].pos.as_str(), "CCONJ"))
            });
            if let Some((ci, c)) = object_chunk {
                tokens[c.head].dep = "dobj".to_string();
                tokens[c.head].head = Some(verb);
                used_chunks[ci] = true;
            }
        }
    }
    // remaining function words: punctuation, cc, particles, unassigned
    for i in start..end {
        if i == root || tokens[i].pos == "VERB" || tokens[i].pos == "AUX" { continue; }
        if tokens[i].dep.is_empty() {
            match tokens[i].pos.as_str() {
                "PUNCT" => {
                    tokens[i].dep = "punct".to_string();
                    let prev = (start..i).rev().find(|&k| tokens[k].head.is_some());
                    tokens[i].head = prev.or(Some(root));
                }
                "CCONJ" => {
                    tokens[i].dep = "cc".to_string();
                    let next_head = chunks.iter().find(|c| c.start > i).map(|c| c.head);
                    tokens[i].head = next_head.or(Some(root));
                }
                "SCONJ" => {
                    tokens[i].dep = "mark".to_string();
                    let next_verb = (i + 1..end).find(|&k| tokens[k].pos == "VERB" || tokens[k].pos == "AUX");
                    tokens[i].head = next_verb.or(Some(root));
                }
                "PART" => {
                    tokens[i].dep = "aux".to_string();
                    let prev_verb = (start..i).rev().find(|&k| tokens[k].pos == "VERB" || tokens[k].pos == "AUX");
                    tokens[i].head = prev_verb.or(Some(root));
                }
                _ => {
                    tokens[i].dep = "dep".to_string();
                    tokens[i].head = Some(root);
                }
            }
        }
    }
    let _ = text;
    Some(root)
}

fn raw_passive(tokens: &[TokenInfo], i: usize, language: &str, has_be_aux: bool, has_agent: bool, ends_ed: bool, verb_passive: &mut [bool]) {
    let zh_ja_agent = (language == "zh" || language == "ja") && has_agent;
    verb_passive[i] = (has_be_aux && (ends_ed || has_agent)) || zh_ja_agent;
}

/// Parse dependency labels/heads into tokens (lightweight rule parser).
pub fn parse_dependencies(text: &str, tokens: &mut [TokenInfo], entities: &[Entity], language: &str) {
    adjust_participial_adjectives(tokens);
    let sent_ranges = sentence_token_ranges(text, tokens, entities);
    for (s_start, s_end) in sent_ranges {
        let clauses = token_ranges_to_clauses(tokens, s_start, s_end, language);
        let mut prev_root: Option<usize> = None;
        for (c_start, c_end) in clauses {
            if let Some(root) = parse_clause(text, tokens, entities, language, c_start, c_end, prev_root) {
                prev_root = Some(root);
            }
        }
    }
    // ensure every non-root token has a head and dep (fallback for weird punctuation)
    for i in 0..tokens.len() {
        if tokens[i].head.is_none() && tokens[i].dep.is_empty() {
            tokens[i].dep = if tokens[i].pos == "PUNCT" { "punct".to_string() } else { "dep".to_string() };
        }
    }
}

fn sentence_token_ranges(text: &str, tokens: &[TokenInfo], entities: &[Entity]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if tokens.is_empty() { return out; }
    let mut start_idx = 0usize;
    for i in 0..tokens.len() {
        if i > start_idx {
            let gap = &text[tokens[i - 1].end_char..tokens[i].start_char];
            if gap.contains('\n') {
                out.push((start_idx, i));
                start_idx = i;
            }
        }
        let t = &tokens[i];
        if is_sentence_ender(&t.text) {
            let inside_entity = entities.iter().any(|e| t.start_char >= e.start_char && t.start_char < e.end_char);
            if !inside_entity {
                out.push((start_idx, i + 1));
                start_idx = i + 1;
            }
        }
    }
    if start_idx < tokens.len() { out.push((start_idx, tokens.len())); }
    out
}

// keep unused helper referenced to avoid dead-code warning if compiler config changes
#[allow(dead_code)]
fn _unused_split_contraction() { let _ = split_contraction("", 0); }
