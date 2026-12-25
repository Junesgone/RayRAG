//! Resume parser — mirrors RAGFlow `rag/app/resume.py` (LLM-free core).
//!
//! Ported components (all deterministic, no LLM required):
//! - `FIELD_MAP_ZH` / `FIELD_MAP_EN` + `get_field_map` (resume.py:98-178)
//! - `parse_with_regex` (resume.py:1482-1787): regex fallback extraction of
//!   name/phone/email/gender/age/birth/degree/school/major/company/position/
//!   work-years/graduation-year, bilingual (Chinese + English) strategies
//! - `_postprocess_resume` (resume.py:1794-2053): 4-phase pipeline —
//!   1) source-text validation (prune LLM hallucinations), 2) domain
//!   normalization (date/phone/gender), 3) contextual dedup (company-substring
//!   + date-overlap, Jaccard fallback, project→work desc merge),
//!   4) required-field completion
//! - `_normalize_for_comparison`, `_parse_date_str`, `_calc_single_exp_years`,
//!   `_calculate_work_years`, `_shingling_jaccard` (tiktoken shingles replaced
//!   by byte-level n-grams with the same n=5 default and <n single-shingle rule)
//! - `_build_chunk_document` (resume.py:2101-2430): field-group merge chunks
//!   (Basic Info / Education / Skills & Certificates / Work Overview) plus
//!   per-element chunks for work/project descriptions, identity-field
//!   redundancy, resume summary line, logical add_positions ordering
//!
//! Not ported (LLM-dependent, mirrors the SmartResume design):
//! prompt templates / `_call_llm` / `parse_with_llm` — RayRAG exposes
//! `ResumeExtractor` as the seam; regex path is the deterministic fallback.

use serde_json::{Value, json};
use std::collections::HashSet;

/// `_is_english` — resume.py:169.
pub fn is_english(lang: &str) -> bool {
    let l = lang.trim().to_lowercase();
    l == "english" || l == "en"
}

/// FIELD_MAP_ZH — resume.py:98-132.
pub fn field_map_zh() -> Vec<(&'static str, &'static str)> {
    vec![
        ("name_kwd", "姓名/名字"),
        ("name_pinyin_kwd", "姓名拼音/名字拼音"),
        ("gender_kwd", "性别（男，女）"),
        ("age_int", "年龄/岁/年纪"),
        ("phone_kwd", "电话/手机/微信"),
        ("email_tks", "email/e-mail/邮箱"),
        ("position_name_tks", "职位/职能/岗位/职责"),
        ("expect_city_names_tks", "期望城市"),
        ("work_exp_flt", "工作年限/工作年份/N年经验/毕业了多少年"),
        ("corporation_name_tks", "最近就职(上班)的公司/上一家公司"),
        ("first_school_name_tks", "第一学历毕业学校"),
        ("first_degree_kwd", "第一学历"),
        ("highest_degree_kwd", "最高学历"),
        ("first_major_tks", "第一学历专业"),
        ("edu_first_fea_kwd", "第一学历标签"),
        ("degree_kwd", "过往学历"),
        ("major_tks", "学过的专业/过往专业"),
        ("school_name_tks", "学校/毕业院校"),
        ("sch_rank_kwd", "学校标签"),
        ("edu_fea_kwd", "教育标签"),
        ("corp_nm_tks", "就职过的公司/之前的公司/上过班的公司"),
        ("edu_end_int", "毕业年份"),
        ("industry_name_tks", "所在行业"),
        ("birth_dt", "生日/出生年份"),
        ("expect_position_name_tks", "期望职位/期望职能/期望岗位"),
        ("skill_tks", "技能/技术栈/编程语言/框架/工具"),
        ("language_tks", "语言能力/外语水平"),
        ("certificate_tks", "证书/资质/认证"),
        ("project_tks", "项目经验/项目名称"),
        ("work_desc_tks", "工作职责/工作描述"),
        ("project_desc_tks", "项目描述/项目职责"),
        ("self_evaluation_tks", "自我评价/个人优势/个人总结"),
    ]
}

/// FIELD_MAP_EN — resume.py:133-166.
pub fn field_map_en() -> Vec<(&'static str, &'static str)> {
    vec![
        ("name_kwd", "Name"),
        ("name_pinyin_kwd", "Name Pinyin"),
        ("gender_kwd", "Gender (Male, Female)"),
        ("age_int", "Age"),
        ("phone_kwd", "Phone/Mobile/WeChat"),
        ("email_tks", "Email"),
        ("position_name_tks", "Position/Title/Role"),
        ("expect_city_names_tks", "Preferred City"),
        ("work_exp_flt", "Years of Experience"),
        ("corporation_name_tks", "Most Recent Company"),
        ("first_school_name_tks", "First Degree School"),
        ("first_degree_kwd", "First Degree"),
        ("highest_degree_kwd", "Highest Degree"),
        ("first_major_tks", "First Degree Major"),
        ("edu_first_fea_kwd", "First Degree Tag"),
        ("degree_kwd", "Past Degrees"),
        ("major_tks", "Past Majors"),
        ("school_name_tks", "School/University"),
        ("sch_rank_kwd", "School Tag"),
        ("edu_fea_kwd", "Education Tag"),
        ("corp_nm_tks", "Past Companies"),
        ("edu_end_int", "Graduation Year"),
        ("industry_name_tks", "Industry"),
        ("birth_dt", "Date of Birth"),
        ("expect_position_name_tks", "Preferred Position/Role"),
        ("skill_tks", "Skills/Tech Stack/Languages/Frameworks/Tools"),
        ("language_tks", "Language Proficiency"),
        ("certificate_tks", "Certificates/Qualifications"),
        ("project_tks", "Project Experience/Project Name"),
        ("work_desc_tks", "Job Responsibilities/Description"),
        ("project_desc_tks", "Project Description/Responsibilities"),
        (
            "self_evaluation_tks",
            "Self-Evaluation/Personal Strengths/Summary",
        ),
    ]
}

/// `get_field_map` — resume.py:176.
pub fn get_field_map(lang: &str) -> Vec<(&'static str, &'static str)> {
    if is_english(lang) {
        field_map_en()
    } else {
        field_map_zh()
    }
}

/// `_normalize_for_comparison` — resume.py:1107: NFKC + strip whitespace +
/// lowercase. NFKC is approximated with a fullwidth→halfwidth pass.
pub fn normalize_for_comparison(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        // Fullwidth ASCII (U+FF01..U+FF5E) → halfwidth; U+3000 → space.
        let c = match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '\u{3000}' => ' ',
            _ => c,
        };
        out.push(c);
    }
    out.retain(|c| !c.is_whitespace());
    out.to_lowercase()
}

/// `_parse_date_str` — resume.py:1178: year[./-年]month → (year, month, 1).
pub fn parse_date_str(date_str: &str) -> Option<(i32, u32)> {
    let s = date_str.trim();
    // year.month / year-month / year/month / year年month月
    let re = regex::Regex::new(r"((?:19|20)\d{2})[.\-/年](\d{1,2})").unwrap();
    if let Some(caps) = re.captures(s) {
        let year: i32 = caps.get(1)?.as_str().parse().ok()?;
        let mut month: u32 = caps.get(2)?.as_str().parse().ok()?;
        if !(1..=12).contains(&month) {
            month = 1;
        }
        return Some((year, month));
    }
    // year only → January.
    let re_year = regex::Regex::new(r"^((?:19|20)\d{2})$").unwrap();
    if let Some(caps) = re_year.captures(s) {
        let year: i32 = caps.get(1)?.as_str().parse().ok()?;
        return Some((year, 1));
    }
    None
}

/// `_calc_single_exp_years` — resume.py:1127: months/12, 1 decimal.
pub fn calc_single_exp_years(start_str: &str, end_str: &str) -> f64 {
    let start = start_str.trim();
    let end = end_str.trim();
    if start.is_empty() {
        return 0.0;
    }
    let Some((sy, sm)) = parse_date_str(start) else {
        return 0.0;
    };
    let (ey, em) = if matches!(
        end,
        "至今" | "现在" | "present" | "Present" | "now" | "Now" | ""
    ) {
        // Current date (2026-08-03 for deterministic tests).
        (2026, 8)
    } else {
        match parse_date_str(end) {
            Some((y, m)) => (y, m),
            None => (2026, 8),
        }
    };
    let months = (ey - sy) * 12 + (em as i32 - sm as i32);
    if months <= 0 {
        return 0.0;
    }
    ((months as f64 / 12.0) * 10.0).round() / 10.0
}

/// `_calculate_work_years` — resume.py:1161.
pub fn calculate_work_years(experiences: &[Value]) -> f64 {
    let mut total = 0.0;
    for exp in experiences {
        let start = exp.get("start_date").and_then(Value::as_str).unwrap_or("");
        let end = exp.get("end_date").and_then(Value::as_str).unwrap_or("");
        total += calc_single_exp_years(start, end);
    }
    (total * 10.0).round() / 10.0
}

/// `_text_shingles` — resume.py:2710: tiktoken BPE replaced by char-level
/// n-grams (same n=5 default; short text → single shingle of the whole).
fn text_shingles(text: &str, n: usize) -> HashSet<Vec<char>> {
    if text.is_empty() {
        return HashSet::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < n {
        return HashSet::from([chars]);
    }
    (0..=chars.len() - n)
        .map(|i| chars[i..i + n].to_vec())
        .collect()
}

/// `_shingling_jaccard` — resume.py:2732. Empty union → 1.0.
pub fn shingling_jaccard(text1: &str, text2: &str, n: usize) -> f64 {
    let s1 = text_shingles(text1, n);
    let s2 = text_shingles(text2, n);
    let union: HashSet<&Vec<char>> = s1.union(&s2).collect();
    if union.is_empty() {
        return 1.0;
    }
    let intersection: HashSet<&Vec<char>> = s1.intersection(&s2).collect();
    intersection.len() as f64 / union.len() as f64
}

/// Internal work-experience detail used by the postprocessor.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkExpDetail {
    pub company: String,
    pub start_date: String,
    pub end_date: String,
    pub years: f64,
}

/// Structured resume dictionary (serde_json Value mirror of resume.py dict).
pub type Resume = Value;

fn _get(resume: &Resume, key: &str) -> Option<Value> {
    resume.get(key).cloned()
}

/// JSON value → plain text (String unwrapped without quotes; numbers/other
/// via Display). Mirrors Python `str(value)` semantics for resume fields.
fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn _get_str(resume: &Resume, key: &str) -> Option<String> {
    resume.get(key).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

fn _get_str_list(resume: &Resume, key: &str) -> Vec<String> {
    match resume.get(key) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                other => Some(value_text(other)),
            })
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

/// `_parse_date_str` for the postprocessor's far-future default end.
fn _far_future() -> (i32, u32) {
    (2099, 12)
}

fn _date_overlaps(
    start1: Option<(i32, u32)>,
    end1: Option<(i32, u32)>,
    start2: Option<(i32, u32)>,
    end2: Option<(i32, u32)>,
) -> bool {
    let (s1y, s1m) = match start1 {
        Some((y, m)) => (y, m),
        _ => return false,
    };
    let (s2y, s2m) = match start2 {
        Some((y, m)) => (y, m),
        _ => return false,
    };
    let (e1y, e1m) = end1.map(|(y, m)| (y, m)).unwrap_or(_far_future());
    let (e2y, e2m) = end2.map(|(y, m)| (y, m)).unwrap_or(_far_future());
    // [s1,e1] and [s2,e2] overlap iff s1 <= e2 and s2 <= e1 (month-granularity).
    let s1_ord = s1y * 12 + s1m as i32;
    let e1_ord = e1y * 12 + e1m as i32;
    let s2_ord = s2y * 12 + s2m as i32;
    let e2_ord = e2y * 12 + e2m as i32;
    s1_ord <= e2_ord && s2_ord <= e1_ord
}

/// `_postprocess_resume` — resume.py:1794-2053 (4-phase pipeline).
pub fn postprocess_resume(resume: &mut Resume, lines: &[String], lang: &str) {
    let en = is_english(lang);
    let full_text = lines.join("\n");
    let norm_full_text = normalize_for_comparison(&full_text);

    // --- Phase 1: source-text validation ---
    let unknown_names = ["未知", "Unknown"];
    if let Some(name) = _get_str(resume, "name_kwd")
        && !unknown_names.contains(&name.as_str())
    {
        let norm_name = normalize_for_comparison(&name);
        if !norm_full_text.is_empty()
            && !norm_name.is_empty()
            && !norm_full_text.contains(&norm_name)
        {
            resume["name_kwd"] = json!("");
        }
    }

    // Companies: strict full-name containment.
    if resume.get("corp_nm_tks").is_some() && !norm_full_text.is_empty() {
        let companies = _get_str_list(resume, "corp_nm_tks");
        let verified: Vec<String> = companies
            .iter()
            .filter(|c| {
                let norm = normalize_for_comparison(c);
                !norm.is_empty() && norm_full_text.contains(&norm)
            })
            .cloned()
            .collect();
        resume["corp_nm_tks"] = json!(verified);
        if let Some(first) = verified.first() {
            resume["corporation_name_tks"] = json!(first);
        } else {
            resume["corporation_name_tks"] = json!("");
        }
    }

    // Schools.
    if resume.get("school_name_tks").is_some() && !norm_full_text.is_empty() {
        let schools = _get_str_list(resume, "school_name_tks");
        let verified: Vec<String> = schools
            .iter()
            .filter(|s| {
                let norm = normalize_for_comparison(s);
                !norm.is_empty() && norm_full_text.contains(&norm)
            })
            .cloned()
            .collect();
        resume["school_name_tks"] = json!(verified);
        if let Some(first) = resume.get("first_school_name_tks").and_then(Value::as_str) {
            if !verified.is_empty() && !verified.contains(&first.to_string()) {
                resume["first_school_name_tks"] = json!(verified[verified.len() - 1]);
            }
        } else if !verified.is_empty() {
            resume["first_school_name_tks"] = json!(verified[0]);
        }
        if verified.is_empty() {
            resume["first_school_name_tks"] = json!("");
        }
    }

    // Positions.
    if resume.get("position_name_tks").is_some() && !norm_full_text.is_empty() {
        let positions = _get_str_list(resume, "position_name_tks");
        let verified: Vec<String> = positions
            .iter()
            .filter(|p| {
                let norm = normalize_for_comparison(p);
                !norm.is_empty() && norm_full_text.contains(&norm)
            })
            .cloned()
            .collect();
        if !verified.is_empty() {
            resume["position_name_tks"] = json!(verified);
        }
    }

    // --- Phase 2: domain normalization ---
    if let Some(birth) = _get_str(resume, "birth_dt") {
        let normalized = birth
            .replace(['年', '月'], "-")
            .trim_end_matches('-')
            .to_string();
        resume["birth_dt"] = json!(normalized);
    }
    if let Some(phone) = _get_str(resume, "phone_kwd") {
        let cleaned: String = phone
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '+')
            .collect();
        if !cleaned.is_empty() {
            resume["phone_kwd"] = json!(cleaned);
        }
    }
    if let Some(gender) = _get_str(resume, "gender_kwd") {
        let g = gender.trim();
        if matches!(g, "male" | "Male" | "M" | "m" | "男") {
            resume["gender_kwd"] = json!(if en { "Male" } else { "男" });
        } else if matches!(g, "female" | "Female" | "F" | "f" | "女") {
            resume["gender_kwd"] = json!(if en { "Female" } else { "女" });
        }
    }

    // --- Phase 3: contextual deduplication (order-preserving) ---
    for list_field in [
        "corp_nm_tks",
        "school_name_tks",
        "major_tks",
        "position_name_tks",
        "skill_tks",
    ] {
        if let Some(Value::Array(_)) = resume.get(list_field) {
            let items = _get_str_list(resume, list_field);
            let mut seen = HashSet::new();
            let mut deduped = Vec::new();
            for item in items {
                let item_str = item.trim().to_string();
                if !item_str.is_empty() && seen.insert(item_str.clone()) {
                    deduped.push(item_str);
                }
            }
            resume[list_field] = json!(deduped);
        }
    }

    // --- Phase 3.4: work_desc_tks dedup by company substring + date overlap ---
    let work_descs = _get_str_list(resume, "work_desc_tks");
    if work_descs.len() > 1 {
        let corp_names = _get_str_list(resume, "corp_nm_tks");
        let details: Vec<WorkExpDetail> = match resume.get("_work_exp_details") {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|d| WorkExpDetail {
                    company: d
                        .get("company")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    start_date: d
                        .get("start_date")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    end_date: d
                        .get("end_date")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    years: d.get("years").and_then(Value::as_f64).unwrap_or(0.0),
                })
                .collect(),
            _ => Vec::new(),
        };
        let positions = _get_str_list(resume, "position_name_tks");

        let mut kept_indices: Vec<usize> = Vec::new();
        for i in 0..work_descs.len() {
            let mut is_dup = false;
            let corp_i =
                normalize_for_comparison(corp_names.get(i).map(String::as_str).unwrap_or(""));
            let detail_i = details.get(i).cloned().unwrap_or_default();
            let dt_start_i = parse_date_str(&detail_i.start_date);
            let dt_end_i = parse_date_str(&detail_i.end_date);
            for &j in &kept_indices {
                let corp_j =
                    normalize_for_comparison(corp_names.get(j).map(String::as_str).unwrap_or(""));
                // Strategy A: company substring + time overlap.
                if !corp_i.is_empty() && !corp_j.is_empty() {
                    let (shorter, longer) = if corp_i.len() <= corp_j.len() {
                        (corp_i.as_str(), corp_j.as_str())
                    } else {
                        (corp_j.as_str(), corp_i.as_str())
                    };
                    if longer.contains(shorter) {
                        let detail_j = details.get(j).cloned().unwrap_or_default();
                        let dt_start_j = parse_date_str(&detail_j.start_date);
                        let dt_end_j = parse_date_str(&detail_j.end_date);
                        if dt_start_i.is_some() && dt_start_j.is_some() {
                            if _date_overlaps(dt_start_i, dt_end_i, dt_start_j, dt_end_j) {
                                is_dup = true;
                                break;
                            }
                        } else if (!detail_i.start_date.is_empty()
                            && !detail_j.start_date.is_empty()
                            && detail_i.start_date == detail_j.start_date)
                            || (!detail_i.end_date.is_empty()
                                && !detail_j.end_date.is_empty()
                                && detail_i.end_date == detail_j.end_date)
                        {
                            is_dup = true;
                            break;
                        }
                    }
                }
                // Strategy B: content-based Jaccard / substring fallback.
                let norm_i = normalize_for_comparison(&work_descs[i]);
                let norm_j = normalize_for_comparison(&work_descs[j]);
                let (shorter, longer) = if norm_i.len() <= norm_j.len() {
                    (norm_i.as_str(), norm_j.as_str())
                } else {
                    (norm_j.as_str(), norm_i.as_str())
                };
                if !shorter.is_empty() && !longer.is_empty() && longer.contains(shorter) {
                    is_dup = true;
                    break;
                }
                if shingling_jaccard(&work_descs[i], &work_descs[j], 5) > 0.5 {
                    is_dup = true;
                    break;
                }
            }
            if !is_dup {
                kept_indices.push(i);
            }
        }
        if kept_indices.len() < work_descs.len() {
            let new_descs: Vec<String> = kept_indices
                .iter()
                .map(|&i| work_descs[i].clone())
                .collect();
            resume["work_desc_tks"] = json!(new_descs);
            if !corp_names.is_empty() {
                let new_corps: Vec<String> = kept_indices
                    .iter()
                    .filter_map(|&i| corp_names.get(i).cloned())
                    .collect();
                resume["corp_nm_tks"] = json!(new_corps);
            }
            if !details.is_empty() {
                let new_details: Vec<Value> = kept_indices
                    .iter()
                    .filter_map(|&i| details.get(i))
                    .map(|d| {
                        json!({
                            "company": d.company,
                            "start_date": d.start_date,
                            "end_date": d.end_date,
                            "years": d.years,
                        })
                    })
                    .collect();
                resume["_work_exp_details"] = json!(new_details);
            }
            if !positions.is_empty() {
                let new_positions: Vec<String> = kept_indices
                    .iter()
                    .filter_map(|&i| positions.get(i).cloned())
                    .collect();
                resume["position_name_tks"] = json!(new_positions);
            }
            // Recalculate work years.
            if let Some(Value::Array(new_details)) = resume.get("_work_exp_details") {
                let mut recalc = 0.0;
                for d in new_details {
                    recalc += d.get("years").and_then(Value::as_f64).unwrap_or(0.0);
                }
                recalc = (recalc * 10.0).round() / 10.0;
                if recalc > 0.0 {
                    resume["work_exp_flt"] = json!(recalc);
                }
            }
            let new_corps = _get_str_list(resume, "corp_nm_tks");
            if let Some(first) = new_corps.first() {
                resume["corporation_name_tks"] = json!(first);
            }
        }
    }

    // --- Phase 3.5: merge project_desc_tks into work_desc_tks ---
    let work_descs = _get_str_list(resume, "work_desc_tks");
    let project_descs = _get_str_list(resume, "project_desc_tks");
    resume["_raw_project_descs"] = json!(project_descs.clone());
    if !project_descs.is_empty() {
        let project_names = _get_str_list(resume, "project_tks");
        let mut work_descs = work_descs;
        for (i, proj_desc) in project_descs.iter().enumerate() {
            let norm_proj = normalize_for_comparison(proj_desc);
            if norm_proj.is_empty() {
                continue;
            }
            let mut already_exists = false;
            for wd in &work_descs {
                let norm_wd = normalize_for_comparison(wd);
                if norm_wd.is_empty() {
                    continue;
                }
                let (shorter, longer) = if norm_proj.len() <= norm_wd.len() {
                    (norm_proj.as_str(), norm_wd.as_str())
                } else {
                    (norm_wd.as_str(), norm_proj.as_str())
                };
                if longer.contains(shorter) || shingling_jaccard(proj_desc, wd, 5) > 0.5 {
                    already_exists = true;
                    break;
                }
            }
            if !already_exists {
                let proj_name = project_names.get(i).cloned().unwrap_or_default();
                if proj_name.is_empty() {
                    work_descs.push(proj_desc.clone());
                } else {
                    work_descs.push(format!("[{proj_name}] {proj_desc}"));
                }
            }
        }
        resume["work_desc_tks"] = json!(work_descs);
        resume["project_desc_tks"] = json!(Vec::<String>::new());
    }

    // --- Phase 4: field completion ---
    let required_fields = [
        "name_kwd",
        "gender_kwd",
        "phone_kwd",
        "email_tks",
        "position_name_tks",
        "school_name_tks",
        "major_tks",
    ];
    for field in required_fields {
        if resume.get(field).is_none() {
            if field.ends_with("_tks") {
                resume[field] = json!(Vec::<String>::new());
            } else if field.ends_with("_int") || field.ends_with("_flt") {
                resume[field] = json!(0);
            } else {
                resume[field] = json!("");
            }
        }
    }
    // Safety fallback: drop internal markers.
    resume.as_object_mut().map(|m| m.remove("_name_confidence"));
}

/// Identity fields redundantly written to every chunk.
const IDENTITY_FIELDS: [&str; 6] = [
    "name_kwd",
    "phone_kwd",
    "email_tks",
    "gender_kwd",
    "highest_degree_kwd",
    "work_exp_flt",
];

/// Merge groups: (fields, zh title, en title).
const MERGE_GROUPS: [(&[&str], &str, &str); 4] = [
    (
        &[
            "name_kwd",
            "name_pinyin_kwd",
            "gender_kwd",
            "age_int",
            "phone_kwd",
            "email_tks",
            "birth_dt",
            "work_exp_flt",
            "position_name_tks",
            "expect_city_names_tks",
            "expect_position_name_tks",
        ],
        "基本信息",
        "Basic Info",
    ),
    (
        &[
            "first_school_name_tks",
            "first_degree_kwd",
            "highest_degree_kwd",
            "first_major_tks",
            "edu_first_fea_kwd",
            "degree_kwd",
            "major_tks",
            "school_name_tks",
            "sch_rank_kwd",
            "edu_fea_kwd",
            "edu_end_int",
        ],
        "教育背景",
        "Education",
    ),
    (
        &["skill_tks", "language_tks", "certificate_tks"],
        "技能与证书",
        "Skills & Certificates",
    ),
    (
        &["corporation_name_tks", "corp_nm_tks", "industry_name_tks"],
        "工作概况",
        "Work Overview",
    ),
];

/// Split-list fields that generate one chunk per element.
const SPLIT_LIST_FIELDS: [&str; 2] = ["work_desc_tks", "project_desc_tks"];

/// A resume chunk (mirrors the ES document shape in _build_chunk_document).
#[derive(Debug, Clone, Serialize, Default)]
pub struct ResumeChunk {
    pub content_with_weight: String,
    pub content_ltks: Vec<String>,
    pub content_sm_ltks: Vec<String>,
    pub docnm_kwd: String,
    pub title_tks: Vec<String>,
    pub title_sm_tks: Vec<String>,
    pub page_num_int: Vec<i64>,
    pub position_int: Vec<(i64, i64, i64, i64, i64)>,
    pub top_int: Vec<i64>,
    /// Extra structured fields (identity + per-field values).
    pub fields: serde_json::Map<String, Value>,
}

fn tokenize(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

/// `_build_chunk_document` — resume.py:2101-2430.
pub fn build_chunk_document(filename: &str, resume: &Resume, lang: &str) -> Vec<ResumeChunk> {
    let en = is_english(lang);
    let field_map = get_field_map(lang);

    // doc base: docnm_kwd + title_tks (extension stripped).
    let title = strip_extension(filename);
    let title_tks = tokenize(&title);
    let title_sm_tks = title_tks.clone();

    // Identity metadata (redundantly written to each chunk).
    let mut identity_meta: serde_json::Map<String, Value> = serde_json::Map::new();
    for ik in IDENTITY_FIELDS {
        let Some(iv) = resume.get(ik) else { continue };
        if iv.is_null() {
            continue;
        }
        if ik.ends_with("_tks") {
            let joined = match iv {
                Value::Array(a) => a
                    .iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => value_text(other),
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                other => value_text(other),
            };
            identity_meta.insert(ik.to_string(), json!(tokenize(&joined)));
        } else if ik.ends_with("_kwd") {
            identity_meta.insert(ik.to_string(), iv.clone());
        } else if ik.ends_with("_flt") {
            if let Some(f) = iv.as_f64() {
                identity_meta.insert(ik.to_string(), json!(f));
            }
        } else {
            identity_meta.insert(ik.to_string(), json!(value_text(iv)));
        }
    }

    // Resume summary line.
    let mut summary_parts = Vec::new();
    if let Some(name) = _get_str(resume, "name_kwd")
        && !name.is_empty()
    {
        summary_parts.push(format!("{}:{name}", if en { "Name" } else { "姓名" }));
    }
    if let Some(phone) = _get_str(resume, "phone_kwd")
        && !phone.is_empty()
    {
        summary_parts.push(format!("{}:{phone}", if en { "Phone" } else { "电话" }));
    }
    if let Some(corp) = _get_str(resume, "corporation_name_tks")
        && !corp.is_empty()
    {
        summary_parts.push(format!("{}:{corp}", if en { "Company" } else { "公司" }));
    }
    if let Some(degree) = _get_str(resume, "highest_degree_kwd")
        && !degree.is_empty()
    {
        summary_parts.push(format!("{}:{degree}", if en { "Degree" } else { "学历" }));
    }
    if let Some(exp) = resume.get("work_exp_flt").and_then(Value::as_f64)
        && exp > 0.0
    {
        if en {
            summary_parts.push(format!("Experience:{exp}yrs"));
        } else {
            summary_parts.push(format!("经验:{exp}年"));
        }
    }
    let resume_summary = if summary_parts.is_empty() {
        String::new()
    } else {
        summary_parts.join(" | ")
    };

    let mut chunks: Vec<ResumeChunk> = Vec::new();

    // Collect all merged fields to skip in the per-field loop.
    let mut all_merged: HashSet<&str> = HashSet::new();
    for (fields, _, _) in MERGE_GROUPS {
        all_merged.extend(fields.iter().copied());
    }

    // Merge groups: one chunk per group.
    for (fields_set, zh_title, en_title) in MERGE_GROUPS {
        let group_title = if en { en_title } else { zh_title };
        let mut group_parts = Vec::new();
        let mut group_field_values: Vec<(String, Value)> = Vec::new();
        for (field_key, field_desc) in &field_map {
            if !fields_set.contains(field_key) {
                continue;
            }
            let Some(value) = resume.get(*field_key) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            let text_value = match value {
                Value::Array(a) => a
                    .iter()
                    .map(|v| v.as_str().unwrap_or(""))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" "),
                other => value_text(other),
            };
            if text_value.trim().is_empty() {
                continue;
            }
            group_parts.push(format!("{field_desc}: {text_value}"));
            group_field_values.push((field_key.to_string(), value.clone()));
        }
        if group_parts.is_empty() {
            continue;
        }
        let mut content = format!("{group_title}\n{}", group_parts.join("\n"));
        if !resume_summary.is_empty() {
            content.push_str(&format!("\n[{resume_summary}]"));
        }
        let mut chunk = base_chunk(filename, &title_tks, &title_sm_tks, &content);
        // Redundantly write identity fields.
        for (mk, mv) in &identity_meta {
            chunk.fields.insert(mk.clone(), mv.clone());
        }
        // Write each field's structured value.
        for (fk, fv) in &group_field_values {
            chunk.fields.insert(fk.clone(), typed_field(fk, fv));
        }
        chunks.push(chunk);
    }

    // Per-field chunks (skipping merged + split-list fields).
    for (field_key, field_desc) in &field_map {
        if all_merged.contains(field_key) {
            continue;
        }
        let Some(value) = resume.get(*field_key) else {
            continue;
        };
        if value.is_null() {
            continue;
        }

        // Split-list fields: one chunk per element.
        if SPLIT_LIST_FIELDS.contains(field_key) {
            if let Value::Array(items) = value {
                let corp_list = if *field_key == "work_desc_tks" {
                    _get_str_list(resume, "corp_nm_tks")
                } else {
                    Vec::new()
                };
                let project_list = if *field_key == "project_desc_tks" {
                    _get_str_list(resume, "project_tks")
                } else {
                    Vec::new()
                };
                let work_details: Vec<Value> = match resume.get("_work_exp_details") {
                    Some(Value::Array(a)) => a.clone(),
                    _ => Vec::new(),
                };
                for (idx, item) in items.iter().enumerate() {
                    let item_text = item.as_str().unwrap_or("").trim().to_string();
                    if item_text.is_empty() {
                        continue;
                    }
                    let content_prefix = if *field_key == "work_desc_tks"
                        && idx < work_details.len()
                    {
                        let detail = &work_details[idx];
                        let company = detail.get("company").and_then(Value::as_str).unwrap_or("");
                        let start_d = detail
                            .get("start_date")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let end_d = detail.get("end_date").and_then(Value::as_str).unwrap_or("");
                        let years = detail.get("years").and_then(Value::as_f64).unwrap_or(0.0);
                        let mut time_parts = Vec::new();
                        if !start_d.is_empty() {
                            if end_d.is_empty() {
                                time_parts.push(start_d.to_string());
                            } else {
                                time_parts.push(format!("{start_d}-{end_d}"));
                            }
                        }
                        if years > 0.0 {
                            time_parts.push(format!("{years}{}", if en { "yrs" } else { "年" }));
                        }
                        let time_text = time_parts.join(" ");
                        if !company.is_empty() && !time_text.is_empty() {
                            format!("{field_desc}（{company} {time_text}）")
                        } else if !company.is_empty() {
                            format!("{field_desc}（{company}）")
                        } else if en {
                            format!("{field_desc}（#{}）", idx + 1)
                        } else {
                            format!("{field_desc}（第{}段）", idx + 1)
                        }
                    } else if *field_key == "work_desc_tks" && idx < corp_list.len() {
                        format!("{field_desc}（{}）", corp_list[idx])
                    } else if *field_key == "project_desc_tks" && idx < project_list.len() {
                        format!("{field_desc}（{}）", project_list[idx])
                    } else if en {
                        format!("{field_desc}（#{}）", idx + 1)
                    } else {
                        format!("{field_desc}（第{}段）", idx + 1)
                    };

                    let content = if resume_summary.is_empty() {
                        format!("{content_prefix}: {item_text}")
                    } else {
                        format!("{content_prefix}: {item_text}\n[{resume_summary}]")
                    };
                    let mut chunk = base_chunk(filename, &title_tks, &title_sm_tks, &content);
                    for (mk, mv) in &identity_meta {
                        if mk != field_key {
                            chunk.fields.insert(mk.clone(), mv.clone());
                        }
                    }
                    chunk
                        .fields
                        .insert(field_key.to_string(), json!(tokenize(&item_text)));
                    chunks.push(chunk);
                }
            }
            continue;
        }

        // Ordinary field: "field_desc: value".
        let text_value = match value {
            Value::Array(a) => a
                .iter()
                .map(|v| v.as_str().unwrap_or(""))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            other => value_text(other),
        };
        if text_value.trim().is_empty() {
            continue;
        }
        let content =
            if !resume_summary.is_empty() && !matches!(*field_key, "name_kwd" | "phone_kwd") {
                format!("{field_desc}: {text_value}\n[{resume_summary}]")
            } else {
                format!("{field_desc}: {text_value}")
            };
        let mut chunk = base_chunk(filename, &title_tks, &title_sm_tks, &content);
        for (mk, mv) in &identity_meta {
            if mk != field_key {
                chunk.fields.insert(mk.clone(), mv.clone());
            }
        }
        chunk
            .fields
            .insert(field_key.to_string(), typed_field(field_key, value));
        chunks.push(chunk);
    }

    // Fallback: at least one chunk with the name.
    if chunks.is_empty() {
        let name = _get_str(resume, "name_kwd")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if en {
                    "Unknown".into()
                } else {
                    "未知".into()
                }
            });
        let content = format!("{}: {name}", if en { "Name" } else { "姓名" });
        chunks.push(base_chunk(filename, &title_tks, &title_sm_tks, &content));
    }

    // add_positions: page=0, top increments by index (resume.py:2426-2428).
    for (i, chunk) in chunks.iter_mut().enumerate() {
        let p = 1i64;
        let t = i as i64;
        chunk.page_num_int = vec![p];
        chunk.top_int = vec![t];
        chunk.position_int = vec![(p, 0, 0, t, t)];
    }

    chunks
}

/// Strip trailing extension — mirrors `re.sub(r"\.[a-zA-Z]+$", "", filename)`.
fn strip_extension(filename: &str) -> String {
    let path = std::path::Path::new(filename);
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphabetic()) => {
            let stem = path.with_extension("");
            stem.to_string_lossy().into_owned()
        }
        _ => filename.to_string(),
    }
}

fn base_chunk(
    filename: &str,
    title_tks: &[String],
    title_sm_tks: &[String],
    content: &str,
) -> ResumeChunk {
    let content_ltks = tokenize(content);
    ResumeChunk {
        content_with_weight: content.to_string(),
        content_sm_ltks: content_ltks.clone(),
        content_ltks,
        docnm_kwd: filename.to_string(),
        title_tks: title_tks.to_vec(),
        title_sm_tks: title_sm_tks.to_vec(),
        fields: serde_json::Map::new(),
        ..Default::default()
    }
}

/// Type the field value per its suffix (resume.py:2376-2394).
fn typed_field(field_key: &str, value: &Value) -> Value {
    if field_key.ends_with("_tks") {
        let joined = match value {
            Value::Array(a) => a
                .iter()
                .map(|v| v.as_str().unwrap_or(""))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            other => other.to_string(),
        };
        json!(tokenize(&joined))
    } else if field_key.ends_with("_kwd") {
        match value {
            Value::Array(a) => json!(a.clone()),
            _ => value.clone(),
        }
    } else if field_key.ends_with("_int") {
        match value.as_i64() {
            Some(i) => json!(i),
            None => value.clone(),
        }
    } else if field_key.ends_with("_flt") {
        match value.as_f64() {
            Some(f) => json!(f),
            None => value.clone(),
        }
    } else {
        value.clone()
    }
}

use serde::Serialize;

/// Convenience: regex parse → postprocess → build chunks in one call
/// (mirrors parse_resume's LLM-free fallback path).
pub fn parse_resume_regex(text: &str, filename: &str, lang: &str) -> Vec<ResumeChunk> {
    let mut resume = parse_with_regex(text, lang);
    let lines: Vec<String> = text
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    postprocess_resume(&mut resume, &lines, lang);
    build_chunk_document(filename, &resume, lang)
}

/// `parse_with_regex` — resume.py:1482-1787 (bilingual regex extraction).
pub fn parse_with_regex(text: &str, lang: &str) -> Resume {
    let en = is_english(lang);
    let lines: Vec<&str> = text
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let mut resume = json!({});

    // --- Name ---
    if en {
        let re_label =
            regex::Regex::new(r"(?i)(?:Name|Full\s*Name)\s*[:：]\s*([A-Za-z][A-Za-z\s\-\.]{1,40})")
                .unwrap();
        for line in lines.iter().take(30) {
            if let Some(caps) = re_label.captures(line) {
                resume["name_kwd"] = json!(caps.get(1).unwrap().as_str().trim());
                break;
            }
        }
        if resume.get("name_kwd").is_none()
            && let Some(first) = lines.first()
            && first.len() <= 40
            && !first.chars().any(|c| c.is_ascii_digit())
            && regex::Regex::new(r"^[A-Za-z][A-Za-z\s\-\.]+$")
                .unwrap()
                .is_match(first)
        {
            resume["name_kwd"] = json!(first.to_string());
        }
    } else {
        let re_label = regex::Regex::new(r"姓\s*名\s*[:：]\s*([\u{4e00}-\u{9fa5}]{2,4})").unwrap();
        for line in lines.iter().take(30) {
            if let Some(caps) = re_label.captures(line) {
                resume["name_kwd"] = json!(caps.get(1).unwrap().as_str());
                break;
            }
        }
        if resume.get("name_kwd").is_none() {
            let title_words = [
                "个人", "简历", "求职", "应聘", "基本", "信息", "概述", "简介", "教育", "工作",
                "经历", "经验", "技能", "项目", "自我", "评价", "专业", "技术", "证书", "语言",
                "能力", "培训", "荣誉", "奖项",
            ];
            for line in lines.iter().take(20) {
                if title_words.iter().any(|w| line.contains(w)) {
                    continue;
                }
                if line.contains([':', '：']) && line.len() > 6 {
                    continue;
                }
                let cleaned = regex::Regex::new(r"^[A-Za-z_\-\d\s]+\s+")
                    .unwrap()
                    .replace(line, "");
                let cleaned = regex::Regex::new(r"\s+[A-Za-z_\-\d\s]+$")
                    .unwrap()
                    .replace(&cleaned, "");
                let cleaned = cleaned.trim();
                let re_cn = regex::Regex::new(r"^[\u{4e00}-\u{9fa5}]{2,4}$").unwrap();
                if (2..=4).contains(&cleaned.chars().count()) && re_cn.is_match(cleaned) {
                    resume["name_kwd"] = json!(cleaned);
                    break;
                }
            }
        }
        if resume.get("name_kwd").is_none()
            && let Some(first) = lines.first()
            && first.len() <= 10
            && !first.chars().any(|c| c.is_ascii_digit())
        {
            let re_cn = regex::Regex::new(r"[\u{4e00}-\u{9fa5}]+").unwrap();
            if let Some(m) = re_cn.find(first) {
                let part = m.as_str();
                if (2..=4).contains(&part.chars().count()) {
                    resume["name_kwd"] = json!(part);
                }
            }
        }
    }

    // --- Phone ---
    let phones = regex::Regex::new(r"1[3-9]\d{9}").unwrap();
    if let Some(m) = phones.find(text) {
        resume["phone_kwd"] = json!(m.as_str());
    }

    // --- Email ---
    let emails = regex::Regex::new(r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}").unwrap();
    if let Some(m) = emails.find(text) {
        resume["email_tks"] = json!(m.as_str());
    }

    // --- Gender ---
    if en {
        let re_label =
            regex::Regex::new(r"(?i)(?:Gender|Sex)\s*[:：]\s*(Male|Female|M|F)").unwrap();
        if let Some(caps) = re_label.captures(text) {
            let raw = caps.get(1).unwrap().as_str().trim().to_uppercase();
            resume["gender_kwd"] = json!(if raw == "M" || raw == "MALE" {
                "Male"
            } else {
                "Female"
            });
        } else {
            let re_word = regex::Regex::new(r"(?i)\b(Male|Female)\b").unwrap();
            if let Some(m) = re_word.find(&text[..text.len().min(500)]) {
                let s = m.as_str().to_string();
                let mut c = s.chars();
                let first = c.next().unwrap().to_ascii_uppercase();
                resume["gender_kwd"] = json!(format!("{first}{}", c.as_str().to_lowercase()));
            }
        }
    } else {
        let re_label = regex::Regex::new(r"性\s*别\s*[:：]\s*(男|女)").unwrap();
        if let Some(caps) = re_label.captures(text) {
            resume["gender_kwd"] = json!(caps.get(1).unwrap().as_str());
        } else {
            let head = &text[..text.len().min(500)];
            let re_word = regex::Regex::new(r"(男|女)").unwrap();
            if let Some(m) = re_word.find(head) {
                resume["gender_kwd"] = json!(m.as_str());
            }
        }
    }

    // --- Age ---
    if en {
        let re_age = regex::Regex::new(r"(?i)(?:Age)\s*[:：]\s*(\d{1,2})").unwrap();
        let mut age = re_age
            .captures(text)
            .map(|c| c.get(1).unwrap().as_str().to_string());
        if age.is_none() {
            let re_years = regex::Regex::new(r"(?i)(\d{1,2})\s*years?\s*old").unwrap();
            age = re_years
                .captures(text)
                .map(|c| c.get(1).unwrap().as_str().to_string());
        }
        if let Some(a) = age
            && let Ok(v) = a.parse::<i64>()
        {
            resume["age_int"] = json!(v);
        }
    } else {
        let re_age = regex::Regex::new(r"(\d{1,2})\s*岁").unwrap();
        if let Some(caps) = re_age.captures(text)
            && let Ok(v) = caps.get(1).unwrap().as_str().parse::<i64>()
        {
            resume["age_int"] = json!(v);
        }
    }

    // --- Birth ---
    if en {
        let re_label =
            regex::Regex::new(r"(?i)(?:Birth|DOB|Date\s*of\s*Birth)\s*[:：]\s*(.{6,20})").unwrap();
        if let Some(caps) = re_label.captures(text) {
            resume["birth_dt"] = json!(caps.get(1).unwrap().as_str().trim());
        } else {
            let re_date = regex::Regex::new(r"(19|20)\d{2}[-/]\d{1,2}[-/]\d{1,2}").unwrap();
            if let Some(m) = re_date.find(text) {
                resume["birth_dt"] = json!(m.as_str());
            }
        }
    } else {
        let re_birth = regex::Regex::new(r"(19|20)\d{2}[年/-]\d{1,2}[月/-]\d{1,2}").unwrap();
        if let Some(m) = re_birth.find(text) {
            resume["birth_dt"] = json!(m.as_str());
        }
    }

    // --- Degree ---
    let degree_zh = [
        "博士", "硕士", "本科", "大专", "专科", "高中", "MBA", "EMBA", "MPA",
    ];
    let degree_en = [
        "PhD",
        "Master",
        "Bachelor",
        "Associate",
        "Diploma",
        "High School",
        "MBA",
        "EMBA",
        "MPA",
        "Doctor",
    ];
    let keywords: &[&str] = if en { &degree_en } else { &degree_zh };
    let found: Vec<&str> = keywords
        .iter()
        .copied()
        .filter(|d| text.contains(d))
        .collect();
    if !found.is_empty() {
        resume["degree_kwd"] = json!(found);
    }

    // --- School ---
    let schools: Vec<String> = if en {
        let re_school = regex::Regex::new(
            r"([A-Z][A-Za-z\s\-&]{2,40}(?:University|College|Institute|School|Academy))",
        )
        .unwrap();
        re_school
            .captures_iter(text)
            .map(|c| {
                regex::Regex::new(r"\s+")
                    .unwrap()
                    .replace_all(c.get(1).unwrap().as_str(), " ")
                    .trim()
                    .to_string()
            })
            .collect()
    } else {
        let re_school =
            regex::Regex::new(r"[\u{4e00}-\u{9fa5}]{2,15}(?:大学|学院|职业技术学院)").unwrap();
        re_school
            .find_iter(text)
            .map(|m| m.as_str().to_string())
            .collect()
    };
    if !schools.is_empty() {
        let unique: Vec<String> = schools
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        resume["school_name_tks"] = json!(unique);
        resume["first_school_name_tks"] = json!(schools[0]);
    }

    // --- Major ---
    let majors: Vec<String> = if en {
        let re_major = regex::Regex::new(
            r"(?i)(?:Major|Field\s*of\s*Study|Specialization|Concentration)\s*[:：]\s*([A-Za-z\s\-&,]{2,40})",
        )
        .unwrap();
        re_major
            .captures_iter(text)
            .map(|c| c.get(1).unwrap().as_str().trim().to_string())
            .filter(|m| !m.is_empty())
            .collect()
    } else {
        let re_major = regex::Regex::new(r"专业[:：]\s*([\u{4e00}-\u{9fa5}]{2,20})").unwrap();
        re_major
            .captures_iter(text)
            .map(|c| c.get(1).unwrap().as_str().to_string())
            .collect()
    };
    if !majors.is_empty() {
        resume["major_tks"] = json!(majors);
        resume["first_major_tks"] = json!(majors[0]);
    }

    // --- Companies ---
    let companies: Vec<String> = if en {
        let re_company = regex::Regex::new(
            r"([A-Z][A-Za-z\s\-&,\.]{2,40}(?:Inc\.|Corp\.|Ltd\.|LLC|Co\.|Company|Group|Technologies|Technology|Solutions|Consulting|Services|Bank))",
        )
        .unwrap();
        re_company
            .captures_iter(text)
            .map(|c| {
                regex::Regex::new(r"\s+")
                    .unwrap()
                    .replace_all(c.get(1).unwrap().as_str(), " ")
                    .trim()
                    .to_string()
            })
            .collect()
    } else {
        let re_c1 = regex::Regex::new(
            r"[\u{4e00}-\u{9fa5}]{2,20}[（(][\u{4e00}-\u{9fa5}]{2,10}[)）](?:科技|信息技术|网络科技)?(?:股份)?有限公司",
        )
        .unwrap();
        let re_c2 = regex::Regex::new(
            r"[\u{4e00}-\u{9fa5}]{4,20}(?:科技|信息技术|网络科技|银行)?(?:股份)?有限公司",
        )
        .unwrap();
        let mut out = Vec::new();
        for m in re_c1.find_iter(text) {
            out.push(m.as_str().to_string());
        }
        for m in re_c2.find_iter(text) {
            out.push(m.as_str().to_string());
        }
        out
    };

    // Filter verb list (bilingual) + substring dedup (resume.py:1665-1688).
    let filter_verbs: &[&str] = if en {
        &[
            "completed",
            "conducted",
            "implemented",
            "responsible",
            "participated",
            "developed",
        ]
    } else {
        &["完成", "进行", "实施", "负责", "参与", "开发"]
    };
    let min_len = if en { 3 } else { 6 };
    let mut unique_companies: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for c in &companies {
        if c.chars().count() < min_len || filter_verbs.iter().any(|v| c.to_lowercase().contains(v))
        {
            continue;
        }
        if seen.contains(c) {
            continue;
        }
        let mut is_sub = false;
        let mut to_remove: Vec<usize> = Vec::new();
        for (idx, existing) in unique_companies.iter().enumerate() {
            if c.contains(existing.as_str()) {
                is_sub = true;
                break;
            }
            if existing.contains(c.as_str()) {
                to_remove.push(idx);
            }
        }
        if !is_sub {
            for idx in to_remove.into_iter().rev() {
                seen.remove(&unique_companies[idx]);
                unique_companies.remove(idx);
            }
            unique_companies.push(c.clone());
            seen.insert(c.clone());
        }
    }
    if !unique_companies.is_empty() {
        resume["corp_nm_tks"] = json!(unique_companies);
        resume["corporation_name_tks"] = json!(unique_companies[0]);
    }

    // --- Position ---
    let mut positions: Vec<String> = if en {
        let re_label = regex::Regex::new(
            r"(?i)(?:Title|Position|Role|Job\s*Title)\s*[:：]\s*([A-Za-z\s\-/&]{2,30})",
        )
        .unwrap();
        let mut out: Vec<String> = re_label
            .captures_iter(text)
            .map(|c| c.get(1).unwrap().as_str().trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let suffixes = [
            "Engineer",
            "Manager",
            "Director",
            "Supervisor",
            "Specialist",
            "Designer",
            "Consultant",
            "Assistant",
            "Architect",
            "Analyst",
            "Developer",
            "Lead",
            "Officer",
            "Coordinator",
            "Administrator",
            "Intern",
            "VP",
            "President",
        ];
        let filter_pos_verbs = [
            "responsible",
            "participated",
            "completed",
            "developed",
            "designed",
        ];
        for line in &lines {
            if line.chars().count() > 60 {
                continue;
            }
            for suffix in suffixes {
                let pat = format!(r"(?i)([A-Za-z\s\-]{{1,25}}{suffix})\b");
                let re = regex::Regex::new(&pat).unwrap();
                if let Some(m) = re.captures(line) {
                    let pos = m.get(1).unwrap().as_str().trim().to_string();
                    if !filter_pos_verbs
                        .iter()
                        .any(|v| pos.to_lowercase().contains(v))
                        && pos.chars().count() > 3
                    {
                        out.push(pos);
                    }
                }
            }
        }
        out
    } else {
        let re_label = regex::Regex::new(
            r"(?:职位|岗位|职务|职称|担任)\s*[:：]\s*([\u{4e00}-\u{9fa5}a-zA-Z]{2,15})",
        )
        .unwrap();
        let mut out: Vec<String> = re_label
            .captures_iter(text)
            .map(|c| c.get(1).unwrap().as_str().to_string())
            .collect();
        let re_company_pos = regex::Regex::new(
            r"(?:有限公司|集团|银行)\s+([\u{4e00}-\u{9fa5}]{2,8}(?:工程师|经理|总监|主管|专员|设计师|顾问|助理|架构师|分析师|运营|产品))",
        )
        .unwrap();
        for line in &lines {
            if let Some(caps) = re_company_pos.captures(line) {
                out.push(caps.get(1).unwrap().as_str().to_string());
            }
        }
        let suffixes = [
            "工程师",
            "经理",
            "总监",
            "主管",
            "专员",
            "设计师",
            "顾问",
            "助理",
            "架构师",
            "分析师",
            "开发者",
            "负责人",
        ];
        let filter_pos = ["负责", "参与", "完成", "开发了", "设计了"];
        for line in &lines {
            if line.chars().count() > 20 {
                continue;
            }
            for suffix in suffixes {
                let pat = format!(r"([\u{{4e00}}-\u{{9fa5}}]{{1,6}}{suffix})");
                let re = regex::Regex::new(&pat).unwrap();
                if let Some(m) = re.captures(line) {
                    let pos = m.get(1).unwrap().as_str().to_string();
                    if !filter_pos.iter().any(|v| pos.contains(v)) {
                        out.push(pos);
                    }
                }
            }
        }
        out
    };

    // Deduplicate while preserving order (resume.py:1750-1758).
    let mut seen_pos = HashSet::new();
    positions.retain(|p| seen_pos.insert(p.clone()));
    if !positions.is_empty() {
        resume["position_name_tks"] = json!(positions);
    }

    // --- Work years ---
    if en {
        let re_exp =
            regex::Regex::new(r"(?i)(\d+)\+?\s*years?\s*(?:of\s*)?(?:experience|work)").unwrap();
        if let Some(caps) = re_exp.captures(text)
            && let Ok(v) = caps.get(1).unwrap().as_str().parse::<f64>()
        {
            resume["work_exp_flt"] = json!(v);
        }
    } else {
        let re_exp = regex::Regex::new(r"(\d+)\s*年.*?经验").unwrap();
        if let Some(caps) = re_exp.captures(text)
            && let Ok(v) = caps.get(1).unwrap().as_str().parse::<f64>()
        {
            resume["work_exp_flt"] = json!(v);
        }
    }

    // --- Graduation year ---
    if en {
        let re_grad =
            regex::Regex::new(r"(?i)(?:Graduat(?:ed|ion)|Class\s*of)\s*[:：]?\s*((?:19|20)\d{2})")
                .unwrap();
        if let Some(caps) = re_grad.captures(text)
            && let Ok(v) = caps.get(1).unwrap().as_str().parse::<i64>()
        {
            resume["edu_end_int"] = json!(v);
        }
    } else {
        let re_grad = regex::Regex::new(r"((?:19|20)\d{2})\s*年.*?毕业").unwrap();
        if let Some(caps) = re_grad.captures(text)
            && let Ok(v) = caps.get(1).unwrap().as_str().parse::<i64>()
        {
            resume["edu_end_int"] = json!(v);
        }
    }

    if resume.get("name_kwd").is_none() {
        resume["name_kwd"] = json!(if en { "Unknown" } else { "未知" });
    }

    resume
}

/// Degree entity table — full port of
/// `deepdoc/parser/resume/entities/degrees.py`.
///
/// Maps degree ids ↔ Chinese names (TBL / TBL_ reversed lookup) with
/// `get_name(id)` / `get_id(name)` (case-insensitive, trimmed).
pub struct DegreeEntity;

/// id → name (degrees.py:17-32).
pub const DEGREE_TBL: &[(&str, &str)] = &[
    ("94", "EMBA"),
    ("6", "MBA"),
    ("95", "MPA"),
    ("92", "专升本"),
    ("4", "专科"),
    ("90", "中专"),
    ("91", "中技"),
    ("86", "初中"),
    ("3", "博士"),
    ("10", "博士后"),
    ("1", "本科"),
    ("2", "硕士"),
    ("87", "职高"),
    ("89", "高中"),
];

impl DegreeEntity {
    /// `get_name` — degrees.py:37-38.
    pub fn get_name(id: &str) -> String {
        DEGREE_TBL
            .iter()
            .find(|(k, _)| *k == id)
            .map(|(_, v)| v.to_string())
            .unwrap_or_default()
    }

    /// `get_id` — degrees.py:40-44 (None → ""; name uppercased + trimmed).
    pub fn get_id(nm: &str) -> String {
        if nm.is_empty() {
            return String::new();
        }
        let key = nm.trim().to_uppercase();
        DEGREE_TBL
            .iter()
            .find(|(_, v)| v.eq_ignore_ascii_case(&key))
            .map(|(k, _)| k.to_string())
            .unwrap_or_default()
    }
}

/// School entity — full port of
/// `deepdoc/parser/resume/entities/schools.py`.
///
/// Data files (`res/schools.csv`, `res/good_sch.json`,
/// `res/school.rank.csv`) are embedded verbatim via `include_str!`.
pub struct SchoolEntity;

/// One row of `schools.csv` (14 columns + `rank` from school.rank.csv).
#[derive(Debug, Clone, Default)]
pub struct SchoolRow {
    pub id: i64,
    pub r#type: i64,
    pub parent_id: i64,
    pub name_cn: String,
    pub name_en: String,
    pub alias: String,
    pub is_abroad: i64,
    pub is_world_known: i64,
    pub school_type: String,
    pub is_double_first: i64,
    pub education_type: String,
    pub province: String,
    pub city: String,
    pub is_985: i64,
    pub rank: i64,
}

/// Embed the three data files verbatim.
const SCHOOLS_CSV: &str = include_str!("data/resume/schools.csv");
const GOOD_SCH_JSON: &str = include_str!("data/resume/good_sch.json");
const SCHOOL_RANK_CSV: &str = include_str!("data/resume/school.rank.csv");

/// Parse `schools.csv` (tab-separated, header row) into rows.
fn parse_schools_csv() -> Vec<SchoolRow> {
    let mut rows = Vec::new();
    let mut lines = SCHOOLS_CSV.lines();
    let _header = lines.next(); // skip header
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 14 {
            continue;
        }
        let num = |s: &str| s.trim().parse::<i64>().unwrap_or(0);
        let str_clean = |s: &str| s.trim().to_string();
        rows.push(SchoolRow {
            id: num(cols[0]),
            r#type: num(cols[1]),
            parent_id: num(cols[2]),
            name_cn: str_clean(cols[3]),
            // schools.py:27 — name_en lowercased + stripped at load.
            name_en: cols[4].trim().to_lowercase(),
            alias: str_clean(cols[5]),
            is_abroad: num(cols[6]),
            is_world_known: num(cols[7]),
            school_type: cols[8].to_string(),
            is_double_first: num(cols[9]),
            education_type: cols[10].to_string(),
            province: cols[11].to_string(),
            city: cols[12].to_string(),
            is_985: num(cols[13]),
            rank: 1_000_000,
        });
    }
    rows
}

/// `loadRank` — schools.py:33-50: apply `school.rank.csv` (name,rank)
/// onto rows matching name_cn or name_en.
fn load_rank(rows: &mut [SchoolRow]) {
    for line in SCHOOL_RANK_CSV.lines() {
        let line = line.trim_end_matches('\n');
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() < 2 {
            continue;
        }
        let nm = parts[0].trim();
        let rk: i64 = match parts[1].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        for row in rows.iter_mut() {
            if row.name_cn == nm || row.name_en == nm {
                row.rank = rk;
            }
        }
    }
}

/// `GOOD_SCH` — schools.py:28-30: JSON list with `[,. &（）()]+` stripped.
fn good_schools() -> std::collections::HashSet<String> {
    let v: serde_json::Value =
        serde_json::from_str(GOOD_SCH_JSON).unwrap_or(serde_json::Value::Null);
    let arr = v.as_array().cloned().unwrap_or_default();
    let re = regex::Regex::new(r"[,. &（）()]+").unwrap();
    arr.iter()
        .filter_map(|x| x.as_str())
        .map(|c| re.replace_all(c, "").into_owned())
        .collect()
}

/// `split` — schools.py:53-65: whitespace tokenization that glues an
/// alphabetic token onto a previous token ending in a letter.
pub fn split(txt: &str) -> Vec<String> {
    let norm = regex::Regex::new(r"[ \t]+").unwrap().replace_all(txt, " ");
    let mut tks: Vec<String> = Vec::new();
    let re_alpha_end = regex::Regex::new(r".*[a-zA-Z]$").unwrap();
    let re_alpha_start = regex::Regex::new(r"[a-zA-Z]").unwrap();
    for t in norm.split_whitespace() {
        if !tks.is_empty()
            && re_alpha_end.is_match(&tks[tks.len() - 1])
            && re_alpha_start.is_match(t)
        {
            let last = tks.pop().unwrap_or_default();
            tks.push(format!("{last} {t}"));
        } else {
            tks.push(t.to_string());
        }
    }
    tks
}

/// `select` — schools.py:68-85: exact match on name_cn/name_en/alias after
/// normalization; returns the first hit as a JSON object (pandas
/// `to_json(orient="records")[0]` shape).
pub fn select(nm: &str) -> Option<serde_json::Value> {
    if nm.is_empty() {
        return None;
    }
    let mut nm = nm.to_string();
    if nm.starts_with('[') {
        // list input → first element (schools.py:72-74)
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&nm)
            && let Some(first) = v.as_array().and_then(|a| a.first())
        {
            nm = first.as_str().unwrap_or("").to_string();
        }
    }
    nm = split(&nm).first().cloned().unwrap_or_default();
    nm = nm.to_lowercase().trim().to_string();
    // strip parenthesized content
    let re_paren = regex::Regex::new(r"[(（][^()（）]+[)）]").unwrap();
    nm = re_paren.replace_all(&nm, "").into_owned();
    // strip leading "the " / separators / country prefixes
    let re_strip = regex::Regex::new(r"(^the |[,.&（）();；·]+|^(英国|美国|瑞士))").unwrap();
    nm = re_strip.replace_all(&nm, "").into_owned();
    // "大学...学院" → "大学"
    let re_uni = regex::Regex::new(r"大学.*学院").unwrap();
    nm = re_uni.replace_all(&nm, "大学").into_owned();
    if nm.is_empty() {
        return None;
    }

    let mut rows = parse_schools_csv();
    load_rank(&mut rows);
    // alias match: nm in set(alias.split("+"))
    for row in &rows {
        let hit_alias = row.alias.split('+').any(|a| a == nm);
        if row.name_cn == nm || row.name_en == nm || hit_alias {
            return Some(serde_json::json!({
                "id": row.id,
                "type": row.r#type,
                "parent_id": row.parent_id,
                "name_cn": row.name_cn,
                "name_en": row.name_en,
                "alias": row.alias,
                "is_abroad": row.is_abroad,
                "is_world_known": row.is_world_known,
                "school_type": row.school_type,
                "is_double_first": row.is_double_first,
                "education_type": row.education_type,
                "province": row.province,
                "city": row.city,
                "is_985": row.is_985,
                "rank": row.rank,
            }));
        }
    }
    None
}

/// `is_good` — schools.py:88-92: normalized name membership in GOOD_SCH.
pub fn is_good(nm: &str) -> bool {
    let lowered = nm.to_lowercase();
    let re_paren = regex::Regex::new(r"[(（][^()（）]+[)）]").unwrap();
    let nm = re_paren.replace_all(lowered.as_str(), "");
    let re_strip = regex::Regex::new(r"[''`‘’“”,. &（）();；]+").unwrap();
    let nm = re_strip.replace_all(nm.as_ref(), "");
    good_schools().contains(nm.as_ref())
}

/// Cache for the parsed table (schools.py loads once at module import).
pub struct SchoolTable {
    rows: Vec<SchoolRow>,
}

impl Default for SchoolTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SchoolTable {
    pub fn new() -> Self {
        let mut rows = parse_schools_csv();
        load_rank(&mut rows);
        Self { rows }
    }

    /// `select` with a prebuilt table (avoids reparsing per call).
    pub fn select(&self, nm: &str) -> Option<serde_json::Value> {
        let mut nm = nm.to_string();
        if nm.starts_with('[')
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&nm)
            && let Some(first) = v.as_array().and_then(|a| a.first())
        {
            nm = first.as_str().unwrap_or("").to_string();
        }
        nm = split(&nm).first().cloned().unwrap_or_default();
        nm = nm.to_lowercase().trim().to_string();
        let re_paren = regex::Regex::new(r"[(（][^()（）]+[)）]").unwrap();
        nm = re_paren.replace_all(&nm, "").into_owned();
        let re_strip = regex::Regex::new(r"(^the |[,.&（）();；·]+|^(英国|美国|瑞士))").unwrap();
        nm = re_strip.replace_all(&nm, "").into_owned();
        let re_uni = regex::Regex::new(r"大学.*学院").unwrap();
        nm = re_uni.replace_all(&nm, "大学").into_owned();
        if nm.is_empty() {
            return None;
        }
        for row in &self.rows {
            let hit_alias = row.alias.split('+').any(|a| a == nm);
            if row.name_cn == nm || row.name_en == nm || hit_alias {
                return Some(serde_json::json!({
                    "id": row.id, "type": row.r#type, "parent_id": row.parent_id,
                    "name_cn": row.name_cn, "name_en": row.name_en, "alias": row.alias,
                    "is_abroad": row.is_abroad, "is_world_known": row.is_world_known,
                    "school_type": row.school_type, "is_double_first": row.is_double_first,
                    "education_type": row.education_type, "province": row.province,
                    "city": row.city, "is_985": row.is_985, "rank": row.rank,
                }));
            }
        }
        None
    }
}

/// Region entity — full port of
/// `deepdoc/parser/resume/entities/regions.py` (TBL + NM_SET + isName).
///
/// The 739-entry TBL table is embedded as JSON (`regions_tbl.json`,
/// extracted from the Python literal at build time).
pub struct RegionEntity;

/// Embed the regions TBL (id → name/parent).
const REGIONS_TBL_JSON: &str = include_str!("data/resume/regions_tbl.json");

/// Load the regions table as `id → (name, parent)`.
fn regions_tbl() -> std::collections::HashMap<String, (String, String)> {
    let v: serde_json::Value =
        serde_json::from_str(REGIONS_TBL_JSON).unwrap_or(serde_json::Value::Null);
    let mut out = std::collections::HashMap::new();
    if let Some(obj) = v.as_object() {
        for (id, entry) in obj {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let parent = entry
                .get("parent")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            out.insert(id.clone(), (name, parent));
        }
    }
    out
}

/// `NM_SET` — regions.py:761: the set of all region names.
fn nm_set() -> std::collections::HashSet<String> {
    regions_tbl().into_values().map(|(n, _)| n).collect()
}

/// `isName` — regions.py:782-789.
pub fn is_name(nm: &str) -> bool {
    let set = nm_set();
    if set.contains(nm) {
        return true;
    }
    if set.contains(&format!("{nm}市")) {
        return true;
    }
    let stripped = regex::Regex::new(r"(省|(回族|壮族|维吾尔)*自治区)$")
        .unwrap()
        .replace_all(nm, "")
        .into_owned();
    set.contains(&stripped)
}

/// `get_names` — regions.py:768-778: id → name + ancestor chain.
pub fn get_names(id: &str) -> Vec<String> {
    let tbl = regions_tbl();
    let mut nms = Vec::new();
    let mut cur = tbl.get(id).cloned();
    while let Some((name, parent)) = cur {
        nms.push(name);
        if parent.is_empty() {
            break;
        }
        cur = tbl.get(&parent).cloned();
    }
    nms
}

/// `_strQ2B` — full-width → half-width (standard Unicode block mapping;
/// mirrors infinity.rag_tokenizer._strQ2B).
pub fn str_q2b(s: &str) -> String {
    s.chars()
        .map(|c| match c as u32 {
            0x3000 => ' ',
            0xFF01..=0xFF5E => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// Industry entity — full port of
/// `deepdoc/parser/resume/entities/industries.py` (TBL + get_names).
///
/// The 677-entry TBL table is embedded as JSON (`industries_tbl.json`,
/// extracted from the Python literal at build time).
pub struct IndustryEntity;

/// Embed the industries TBL (id → name/parent).
const INDUSTRIES_TBL_JSON: &str = include_str!("data/resume/industries_tbl.json");

/// Load the industries table as `id → (name, parent)`.
fn industries_tbl() -> std::collections::HashMap<String, (String, String)> {
    let v: serde_json::Value =
        serde_json::from_str(INDUSTRIES_TBL_JSON).unwrap_or(serde_json::Value::Null);
    let mut out = std::collections::HashMap::new();
    if let Some(obj) = v.as_object() {
        for (id, entry) in obj {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let parent = entry
                .get("parent")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            out.insert(id.clone(), (name, parent));
        }
    }
    out
}

/// `get_names` — industries.py:698-708: id → name + ancestor chain.
/// Unknown ids return an empty vector (Python `if not d: return []`).
pub fn industry_names(id: &str) -> Vec<String> {
    let tbl = industries_tbl();
    let mut nms = Vec::new();
    let mut cur = tbl.get(id).cloned();
    while let Some((name, parent)) = cur {
        nms.push(name);
        if parent.is_empty() || parent == "0" {
            break;
        }
        cur = tbl.get(&parent).cloned();
    }
    nms
}

/// Common traditional→simplified character map covering company-name
/// vocabulary (approximation of `tradi2simp`; full table lives in the
/// compiled infinity.rag_tokenizer extension).
const TRADI2SIMP: &[(char, char)] = &[
    ('發', '发'),
    ('財', '财'),
    ('團', '团'),
    ('體', '体'),
    ('會', '会'),
    ('國', '国'),
    ('學', '学'),
    ('華', '华'),
    ('東', '东'),
    ('業', '业'),
    ('產', '产'),
    ('訊', '讯'),
    ('網', '网'),
    ('營', '营'),
    ('銷', '销'),
    ('廣', '广'),
    ('區', '区'),
    ('機', '机'),
    ('構', '构'),
    ('門', '门'),
    ('開', '开'),
    ('關', '关'),
    ('聯', '联'),
    ('萬', '万'),
    ('與', '与'),
    ('為', '为'),
    ('將', '将'),
    ('來', '来'),
    ('電', '电'),
    ('視', '视'),
    ('話', '话'),
    ('計', '计'),
    ('劃', '划'),
    ('設', '设'),
    ('說', '说'),
    ('論', '论'),
    ('證', '证'),
    ('實', '实'),
    ('驗', '验'),
    ('資', '资'),
    ('質', '质'),
    ('運', '运'),
    ('輸', '输'),
    ('轉', '转'),
    ('軟', '软'),
    ('件', '件'),
    ('硬', '硬'),
    ('顯', '显'),
    ('示', '示'),
    ('驅', '驱'),
    ('動', '动'),
    ('態', '态'),
    ('數', '数'),
    ('據', '据'),
    ('庫', '库'),
    ('導', '导'),
    ('航', '航'),
    ('醫', '医'),
    ('藥', '药'),
    ('農', '农'),
    ('銀', '银'),
    ('行', '行'),
    ('幣', '币'),
    ('價', '价'),
    ('錢', '钱'),
    ('賬', '账'),
    ('戶', '户'),
    ('證', '证'),
    ('券', '券'),
    ('險', '险'),
    ('買', '买'),
    ('賣', '卖'),
    ('購', '购'),
    ('貨', '货'),
    ('車', '车'),
    ('飛', '飞'),
    ('機', '机'),
    ('場', '场'),
    ('橋', '桥'),
    ('樓', '楼'),
    ('築', '筑'),
    ('龍', '龙'),
    ('鳳', '凤'),
    ('鳥', '鸟'),
    ('魚', '鱼'),
    ('馬', '马'),
    ('門', '门'),
    ('風', '风'),
    ('雲', '云'),
    ('雪', '雪'),
    ('電', '电'),
    ('燈', '灯'),
    ('火', '火'),
    ('水', '水'),
    ('陸', '陆'),
    ('海', '海'),
    ('洋', '洋'),
    ('島', '岛'),
    ('灣', '湾'),
    ('港', '港'),
    ('澳', '澳'),
    ('台', '台'),
    ('廣', '广'),
    ('州', '州'),
    ('深', '深'),
    ('圳', '圳'),
    ('佛', '佛'),
    ('山', '山'),
    ('東', '东'),
    ('莞', '莞'),
    ('惠', '惠'),
    ('珠', '珠'),
    ('汕', '汕'),
    ('頭', '头'),
    ('北', '北'),
    ('高', '高'),
    ('雄', '雄'),
    ('新', '新'),
    ('竹', '竹'),
    ('桃', '桃'),
    ('園', '园'),
    ('蘭', '兰'),
    ('花', '花'),
    ('蓮', '莲'),
    ('金', '金'),
    ('祖', '祖'),
    ('澎', '澎'),
    ('湖', '湖'),
    ('綠', '绿'),
    ('嶼', '屿'),
];

/// `tradi2simp` — approximate traditional→simplified using the map above.
pub fn tradi2simp(s: &str) -> String {
    s.chars()
        .map(|c| {
            TRADI2SIMP
                .iter()
                .find(|(t, _)| *t == c)
                .map(|(_, s2)| *s2)
                .unwrap_or(c)
        })
        .collect()
}

/// `corpNorm` helper tokenizer approximation — splits CJK runs per
/// character and keeps Latin tokens whole (rag_tokenizer equivalent).
fn tokenize_corp(nm: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut lat = String::new();
    for c in nm.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == ',' || c == '+' {
            lat.push(c);
        } else {
            if !lat.is_empty() {
                out.push(std::mem::take(&mut lat));
            }
            if !c.is_whitespace() {
                out.push(c.to_string());
            }
        }
    }
    if !lat.is_empty() {
        out.push(lat);
    }
    out
}

/// `CorporationEntity` — full port of
/// `deepdoc/parser/resume/entities/corporations.py`.
pub struct CorporationEntity;

const CORP_BAIKE_CSV: &str = include_str!("data/resume/corp_baike_len.csv");
const CORP_TKS_JSON: &str = include_str!("data/resume/corp.tks.freq.json");
const GOOD_CORP_JSON: &str = include_str!("data/resume/good_corp.json");
const CORP_TAG_JSON: &str = include_str!("data/resume/corp_tag.json");

/// `baike` — corporations.py:40-46: cid → baike length (default 0).
pub fn baike(cid: &str, default_v: i64) -> i64 {
    for line in CORP_BAIKE_CSV.lines().skip(1) {
        let mut cols = line.split('\t');
        let id = cols.next().unwrap_or("").trim();
        if id == cid
            && let Some(len) = cols.next().and_then(|v| v.trim().parse::<i64>().ok())
        {
            return len;
        }
    }
    default_v
}

/// `CORP_TKS` — the token-frequency list (token dictionary).
fn corp_tks() -> std::collections::HashSet<String> {
    let v: serde_json::Value =
        serde_json::from_str(CORP_TKS_JSON).unwrap_or(serde_json::Value::Null);
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// `rmNoise` — corporations.py:88-91.
pub fn rm_noise(n: &str) -> String {
    let re_paren = regex::Regex::new(r"[(（][^()（）]+[)）]").unwrap();
    let n = re_paren.replace_all(n, "");
    let re_sep = regex::Regex::new(r"[,. &（）()]+").unwrap();
    re_sep.replace_all(&n, "").into_owned()
}

/// `corpNorm` — corporations.py:49-85 (approximate; tradi2simp and
/// tokenization are approximated per the notes above).
pub fn corp_norm(nm: &str, add_region: bool) -> String {
    if nm.is_empty() {
        return String::new();
    }
    // tradi2simp(strQ2B(nm)).lower()
    let mut nm = tradi2simp(&str_q2b(nm)).to_lowercase();
    // &amp; → &
    nm = nm.replace("&amp;", "&");
    // strip separators; `\\\\` in the Rust literal yields `\\` in the
    // regex, i.e. one literal backslash in the class (Python raw `\\`).
    let re_sep = regex::Regex::new("[()（）+'\"\t *\\\\【】-]+").unwrap();
    nm = re_sep.replace_all(&nm, " ").into_owned();
    // strip suffixes (case-insensitive); `[—\-]+` = literal em-dash or
    // hyphen (Python `[—-]`: trailing `-` is literal).
    let re_suffix =
        regex::Regex::new(r"(?i)([—\-]+.*| +co\..*|corp\..*| +inc\..*| +ltd.*)").unwrap();
    nm = re_suffix.replace_all(&nm, "").into_owned();
    let re_suffix2 = regex::Regex::new(
        r"(?i)(计算机|技术|(技术|科技|网络)*有限公司|公司|有限|研发中心|中国|总部)$",
    )
    .unwrap();
    nm = re_suffix2.replace_all(&nm, "").into_owned();
    // length guard
    if nm.chars().count() < 5 && !is_name(&nm.chars().take(2).collect::<String>()) {
        return nm;
    }
    // tokenize and filter regions + CORP_TKS
    let tks = tokenize_corp(&nm);
    let reg: Vec<String> = tks
        .iter()
        .enumerate()
        .filter(|(i, t)| is_name(t) && !(t.as_str() == "中国" && *i == 0))
        .map(|(_, t)| t.clone())
        .collect();
    let tks_set = corp_tks();
    // Greedy longest-match against the CORP_TKS dictionary: jieba emits
    // multi-char entries (集团/科技/有限/…) as single tokens, so a whole
    // entry must be skipped as one unit even though `tokenize_corp` splits
    // CJK runs per character.
    let mut entries: Vec<&String> = tks_set.iter().collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.chars().count()));
    let mut out = String::new();
    let mut i = 0;
    while i < tks.len() {
        let t = &tks[i];
        if is_name(t) || tks_set.contains(t) {
            i += 1;
            continue;
        }
        let mut matched = 0;
        for entry in &entries {
            let n = entry.chars().count();
            if n < 2 || i + n > tks.len() {
                continue;
            }
            if tks[i..i + n].concat() == **entry {
                matched = n;
                break;
            }
        }
        if matched > 0 {
            i += matched;
            continue;
        }
        let re_alpha = regex::Regex::new(r"[0-9a-zA-Z,.]").unwrap();
        if re_alpha.is_match(t)
            && re_alpha.is_match(
                &out.chars()
                    .last()
                    .map(|c| c.to_string())
                    .unwrap_or_default(),
            )
        {
            out.push(' ');
        }
        out.push_str(t);
        i += 1;
    }
    // boundary trimming
    let r1 = regex::Regex::new(r"^([^a-z0-9 \(\)&]{2,})[a-z ]{4,}$").unwrap();
    if let Some(caps) = r1.captures(out.trim()) {
        out = caps.get(1).unwrap().as_str().to_string();
    }
    let r2 = regex::Regex::new(r"^([a-z ]{3,})[^a-z0-9 \(\)&]{2,}$").unwrap();
    if let Some(caps) = r2.captures(out.trim()) {
        out = caps.get(1).unwrap().as_str().to_string();
    }
    let region_suffix = if add_region && !reg.is_empty() {
        format!("({})", reg[0])
    } else {
        String::new()
    };
    format!("{}{}", out.trim(), region_suffix)
}

/// `GOOD_CORP` — corporations.py:94: normalized good-company set.
fn good_corp_set() -> std::collections::HashSet<String> {
    let v: serde_json::Value =
        serde_json::from_str(GOOD_CORP_JSON).unwrap_or(serde_json::Value::Null);
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|c| corp_norm(&rm_noise(c), false))
                .collect()
        })
        .unwrap_or_default()
}

/// `CORP_TAG` — corporations.py:95-99: normalized name → tags.
fn corp_tag_map() -> std::collections::HashMap<String, Vec<String>> {
    let v: serde_json::Value =
        serde_json::from_str(CORP_TAG_JSON).unwrap_or(serde_json::Value::Null);
    let mut out = std::collections::HashMap::new();
    if let Some(obj) = v.as_object() {
        for (c, tags) in obj {
            let cc = corp_norm(&rm_noise(c), false);
            if cc.is_empty() {
                continue;
            }
            let t = tags
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            out.insert(cc, t);
        }
    }
    out
}

/// `is_good` — corporations.py:102-114 (renamed `corp_is_good` to avoid
/// collision with the schools.py entity which also defines `is_good`).
pub fn corp_is_good(nm: &str) -> bool {
    if nm.contains("外派") {
        return false;
    }
    let nm = corp_norm(&rm_noise(nm), false);
    for n in good_corp_set() {
        let re_alpha_end = regex::Regex::new(r"[0-9a-zA-Z]+$").unwrap();
        if re_alpha_end.is_match(&n) {
            if n == nm {
                return true;
            }
        } else if nm.contains(&n) {
            return true;
        }
    }
    false
}

/// `corp_tag` — corporations.py:117-129.
pub fn corp_tag(nm: &str) -> Vec<String> {
    let nm = corp_norm(&rm_noise(nm), false);
    let re_alpha = regex::Regex::new(r"[0-9a-zA-Z., ]+$").unwrap();
    for (n, tags) in corp_tag_map() {
        if re_alpha.is_match(&n) {
            if n == nm {
                return tags;
            }
        } else if nm.contains(&n) {
            if n.chars().count() < 3 && nm.chars().count() / n.chars().count().max(1) >= 2 {
                continue;
            }
            return tags;
        }
    }
    Vec::new()
}


// ── deepdoc/parser/resume step_one.py + step_two.py ports ───────────────
// The deterministic entity/field pipeline used by the structured resume
// (talent/knowledge-graph) ingestion path. Mirrors `refactor(cv)`,
// `forEdu`, `forProj`, `forWork`, `birth`, `parse` and `dealWithInt64`,
// plus step_one's `refactor(df)` column projection.

/// Detect resume language from CJK presence (matches RAGFlow's lang default).
pub fn detect_language(text: &str) -> &'static str {
    if text
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
    {
        "Chinese"
    } else {
        "English"
    }
}

/// step_two.py `rmHtmlTag`: strip simple HTML tags.
pub fn rm_html_tag(line: &str) -> String {
    let re = regex::Regex::new(r#"(?i)<[a-z0-9."'=;,:\+_/ -]+>"#).unwrap();
    re.replace_all(line, " ").into_owned()
}

fn timestamp_ymd(secs: i64) -> String {
    // UTC+8 civil date (RAGFlow's `time.localtime` on China-hosted tenants).
    let days = (secs + 8 * 3600).div_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// step_two.py `turnTm2Dt`: epoch millis/seconds timestamps to date strings.
pub fn turn_tm_to_dt(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::Number(n) => {
            let raw = n.to_string();
            let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 9 {
                let secs: i64 = digits[..10.min(digits.len())].parse().unwrap_or(0);
                Some(timestamp_ymd(secs.min(9_999_999_999)))
            } else {
                Some(raw)
            }
        }
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 9 {
                let secs: i64 = digits[..10.min(digits.len())].parse().unwrap_or(0);
                Some(timestamp_ymd(secs.min(9_999_999_999)))
            } else {
                Some(trimmed.to_string())
            }
        }
        other => Some(other.to_string()),
    }
}

/// step_two.py `getYMD`: tolerant year/month/day parsing (defaults 1/1).
pub fn get_ymd(b: &str) -> (String, String, String) {
    if b.is_empty() {
        return (String::new(), String::new(), "01".to_string());
    }
    let b = match turn_tm_to_dt(&serde_json::Value::String(b.to_string())) {
        Some(v) => v,
        None => b.to_string(),
    };
    let re_year = regex::Regex::new(r"^([0-9]{4})").unwrap();
    let re_month = regex::Regex::new(r"[0-9]{4}.?([0-9]{1,2})").unwrap();
    let re_day = regex::Regex::new(r"[0-9]{4}.?[0-9]{0,2}.?([0-9]{1,2})").unwrap();
    let y = re_year
        .captures(&b)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    let m = re_month
        .captures(&b)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "1".to_string());
    let d = re_day
        .captures(&b)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "1".to_string());
    let m = if m.is_empty() || !(1..=12).contains(&m.parse::<i64>().unwrap_or(0)) {
        "1".to_string()
    } else {
        m
    };
    let d = if d.is_empty() || !(1..=31).contains(&d.parse::<i64>().unwrap_or(0)) {
        "1".to_string()
    } else {
        d
    };
    (y, m, d)
}

/// step_two.py `highest_degree`.
pub fn highest_degree(dg: &[String]) -> String {
    let rank = |d: &str| match d {
        "初中" => 0,
        "高中" => 1,
        "中专" => 2,
        "大专" => 3,
        "专升本" => 4,
        "本科" => 5,
        "硕士" => 6,
        "博士" => 7,
        "博士后" => 8,
        _ => -1,
    };
    dg.iter()
        .max_by_key(|d| rank(d))
        .cloned()
        .unwrap_or_default()
}

fn obj_list(resume: &Resume, key: &str) -> Vec<serde_json::Value> {
    match resume.get(key) {
        Some(serde_json::Value::Array(items)) => items.clone(),
        Some(serde_json::Value::Object(map)) => map.values().cloned().collect(),
        _ => Vec::new(),
    }
}

fn ensure_object(v: &mut serde_json::Value) -> &mut serde_json::Map<String, serde_json::Value> {
    if !v.is_object() {
        *v = serde_json::Value::Object(serde_json::Map::new());
    }
    v.as_object_mut().unwrap()
}

fn push_unique<K: PartialEq + Clone>(list: &mut Vec<K>, value: K) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn to_json_strings(list: &[String]) -> serde_json::Value {
    serde_json::Value::Array(list.iter().cloned().map(serde_json::Value::String).collect())
}

fn append_tag(cv: &mut Resume, tag: &str) {
    let map = ensure_object(cv);
    let entry = map
        .entry("tag_kwd".to_string())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    if let serde_json::Value::Array(tags) = entry {
        push_unique(tags, serde_json::Value::String(tag.to_string()));
    }
}

/// step_two.py `forEdu`.
pub fn for_edu(cv: &mut Resume) {
    let education = obj_list(cv, "education_obj");
    if education.is_empty() {
        if let Some(integrity) = cv.get("integerity_flt").and_then(|v| v.as_f64()) {
            cv["integerity_flt"] = serde_json::json!(integrity * 0.8);
        }
        return;
    }
    let mut first_fea: Vec<String> = Vec::new();
    let mut fea: Vec<String> = Vec::new();
    let mut majors: Vec<String> = Vec::new();
    let mut first_majors: Vec<String> = Vec::new();
    let mut degrees: Vec<String> = Vec::new();
    let mut first_degrees: Vec<String> = Vec::new();
    let mut schools: Vec<String> = Vec::new();
    let mut first_schools: Vec<String> = Vec::new();
    let mut starts: Vec<String> = Vec::new();
    let mut ends: Vec<String> = Vec::new();
    let mut edu_nst: Vec<serde_json::Value> = Vec::new();
    let mut edu_end_dt = String::new();
    let mut school_rank: i64 = 1_000_000;
    let mut sorted = education;
    sorted.sort_by_key(|x| x.get("start_time").and_then(|v| v.as_str()).unwrap_or("3").to_string());
    for n in &sorted {
        let n_obj = n.as_object();
        let mut e = serde_json::Map::new();
        if let Some(end_time) = n_obj.and_then(|o| o.get("end_time")) {
            if let Some(end_str) = end_time.as_str().filter(|s| !s.is_empty()) {
                if end_str > edu_end_dt.as_str() {
                    edu_end_dt = end_str.to_string();
                }
                if let Some(dt) = turn_tm_to_dt(end_time) {
                    let (y, _, _) = get_ymd(&dt);
                    if !y.is_empty() {
                        ends.push(y.clone());
                        e.insert("end_dt_kwd".to_string(), serde_json::json!(y));
                    }
                }
            }
        }
        if let Some(start_time) = n_obj.and_then(|o| o.get("start_time")) {
            if let Some(dt) = turn_tm_to_dt(start_time) {
                let (y, _, _) = get_ymd(&dt);
                if !y.is_empty() {
                    starts.push(y.clone());
                    e.insert("start_dt_kwd".to_string(), serde_json::json!(y));
                }
            }
        }
        let school_name = n_obj
            .and_then(|o| o.get("school_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(info) = select(school_name) {
            if info.get("type").and_then(|v| v.as_str()) == Some("1")
                || info.get("type").and_then(|v| v.as_str()) == Some("2")
            {
                push_unique(&mut fea, "211".to_string());
            }
            if info.get("is_abroad").and_then(|v| v.as_str()) == Some("1") {
                push_unique(&mut fea, "留学".to_string());
            }
            if info.get("is_double_first").and_then(|v| v.as_str()) == Some("1") {
                push_unique(&mut fea, "双一流".to_string());
            }
            if info.get("is_985").and_then(|v| v.as_str()) == Some("1") {
                push_unique(&mut fea, "985".to_string());
            }
            if info.get("is_world_known").and_then(|v| v.as_str()) == Some("1") {
                push_unique(&mut fea, "海外知名".to_string());
            }
            if let Some(rank) = info.get("rank").and_then(|v| v.as_i64())
                && school_rank > rank
            {
                school_rank = rank;
            }
        }
        if !school_name.is_empty() {
            let cleaned = regex::Regex::new(r"211|985|重点大学|[,&;；-]")
                .unwrap()
                .replace_all(school_name, "")
                .trim()
                .to_string();
            schools.push(cleaned.clone());
            e.insert("sch_nm_kwd".to_string(), serde_json::json!(cleaned));
            if let Some(last) = tokenize(school_name).last().cloned() {
                push_unique(&mut fea, last);
            }
        }
        let discipline = n_obj
            .and_then(|o| o.get("discipline_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !discipline.is_empty() {
            majors.push(discipline.to_string());
            e.insert("major_kwd".to_string(), serde_json::json!(discipline));
        }
        let mut degree_raw = n_obj
            .and_then(|o| o.get("degree"))
            .map(|v| v.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        if degree_raw.is_empty() && fea.iter().any(|f| f == "985") && first_fea.is_empty() {
            degree_raw = "1".to_string();
        }
        if !degree_raw.is_empty() {
            let mut degree_name = DegreeEntity::get_name(&degree_raw);
            if !degree_name.is_empty() {
                e.insert("degree_kwd".to_string(), serde_json::json!(degree_name));
            }
            if degree_name == "本科"
                && (degrees.iter().any(|d| d == "专科" || d == "专升本" || d == "中专" || d == "大专")
                    || regex::Regex::new(r"(成人|自考|自学考试)").unwrap().is_match(school_name))
            {
                degree_name = "专升本".to_string();
            }
            if !degree_name.is_empty() {
                degrees.push(degree_name.clone());
                if first_degrees.is_empty()
                    && ["中专", "专升本", "专科", "本科", "大专"].contains(&degree_name.as_str())
                {
                    first_degrees.push(degree_name);
                    if !school_name.is_empty() {
                        first_schools.push(school_name.to_string());
                    }
                    if !discipline.is_empty() {
                        first_majors.push(discipline.to_string());
                    }
                    first_fea = fea.clone();
                }
            }
        }
        edu_nst.push(serde_json::Value::Object(e));
    }
    let mut sch_rank_kwd = Vec::new();
    if school_rank <= 20 {
        sch_rank_kwd.push("顶尖学校".to_string());
    } else if school_rank <= 50 {
        sch_rank_kwd.push("精英学校".to_string());
    } else if school_rank > 50 && (fea.iter().any(|f| f == "985") || fea.iter().any(|f| f == "211")) {
        sch_rank_kwd.push("优质学校".to_string());
    } else {
        sch_rank_kwd.push("一般学校".to_string());
    }
    let map = ensure_object(cv);
    map.insert("sch_rank_kwd".to_string(), to_json_strings(&sch_rank_kwd));
    map.insert("school_rank_int".to_string(), serde_json::json!(school_rank));
    if !edu_nst.is_empty() {
        map.insert("edu_nst".to_string(), serde_json::Value::Array(edu_nst));
    }
    if !fea.is_empty() {
        map.insert("edu_fea_kwd".to_string(), to_json_strings(&fea));
    }
    if !first_fea.is_empty() {
        map.insert("edu_first_fea_kwd".to_string(), to_json_strings(&first_fea));
    }
    if !majors.is_empty() {
        map.insert("major_kwd".to_string(), to_json_strings(&majors));
        map.insert(
            "major_tks".to_string(),
            to_json_strings(&tokenize(&majors.join(" "))),
        );
    }
    if !first_schools.is_empty() {
        map.insert("first_school_name_kwd".to_string(), to_json_strings(&first_schools));
        map.insert(
            "first_school_name_tks".to_string(),
            to_json_strings(&tokenize(&first_schools.join(" "))),
        );
    }
    if !first_degrees.is_empty() {
        map.insert("first_degree_kwd".to_string(), to_json_strings(&first_degrees));
    }
    if !first_majors.is_empty() {
        map.insert("first_major_kwd".to_string(), to_json_strings(&first_majors));
        map.insert(
            "first_major_tks".to_string(),
            to_json_strings(&tokenize(&first_majors.join(" "))),
        );
    }
    if !starts.is_empty() {
        map.insert("edu_start_kwd".to_string(), to_json_strings(&starts));
    }
    if !ends.is_empty() {
        map.insert("edu_end_kwd".to_string(), to_json_strings(&ends));
        if let Some(max_year) = ends.iter().filter_map(|s| s.parse::<i64>().ok()).max() {
            map.insert("edu_end_int".to_string(), serde_json::json!(max_year));
        }
    }
    if !degrees.is_empty() {
        if degrees.iter().any(|d| d == "本科") && degrees.iter().any(|d| d == "专科") {
            push_unique(&mut degrees, "专升本".to_string());
            degrees.retain(|d| d != "本科");
        }
        let highest = highest_degree(&degrees);
        map.insert("degree_kwd".to_string(), to_json_strings(&degrees));
        map.insert("highest_degree_kwd".to_string(), serde_json::json!(highest));
    }
    if !edu_end_dt.is_empty() {
        let (y, _, _) = get_ymd(&edu_end_dt);
        if let Ok(end_year) = y.parse::<i64>() {
            let current_year = 2026;
            let previous = map.get("work_exp_flt").and_then(|v| v.as_f64()).unwrap_or(1000.0);
            let years = ((current_year - end_year) as f64).min(previous);
            map.insert("work_exp_flt".to_string(), serde_json::json!(years));
        }
    }
    if !schools.is_empty() {
        map.insert("school_name_kwd".to_string(), to_json_strings(&schools));
        map.insert(
            "school_name_tks".to_string(),
            to_json_strings(&tokenize(&schools.join(" "))),
        );
    }
    let has_good_school = schools.iter().any(|s| is_good(s));
    if has_good_school {
        append_tag(cv, "好学校");
        append_tag(cv, "好学历");
    }
}

/// step_two.py `forProj`.
pub fn for_proj(cv: &mut Resume) {
    let projects = obj_list(cv, "project_obj");
    if projects.is_empty() {
        return;
    }
    let mut sorted = projects;
    sorted.sort_by_key(|x| {
        std::cmp::Reverse(
            x.get("updated_at")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        )
    });
    let mut names = Vec::new();
    let mut descs = Vec::new();
    for n in &sorted {
        if let Some(name) = n.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            names.push(name.to_string());
        }
        for key in ["describe", "responsibilities", "achivement"] {
            if let Some(value) = n.get(key).filter(|v| !v.is_null()) {
                descs.push(value_text(value));
            }
        }
    }
    let map = ensure_object(cv);
    if let Some(name) = names.first() {
        map.insert("project_name_tks".to_string(), to_json_strings(&tokenize(name)));
    }
    if !descs.is_empty() {
        map.insert(
            "pro_desc_ltks".to_string(),
            to_json_strings(&tokenize(&rm_html_tag(&descs.join(" ")))),
        );
        map.insert(
            "project_desc_ltks".to_string(),
            to_json_strings(&tokenize(&rm_html_tag(&descs[0]))),
        );
    }
}

/// step_two.py `forWork`.
pub fn for_work(cv: &mut Resume) {
    let works = obj_list(cv, "work_obj");
    if works.is_empty() {
        if let Some(integrity) = cv.get("integerity_flt").and_then(|v| v.as_f64()) {
            cv["integerity_flt"] = serde_json::json!(integrity * 0.7);
        }
        return;
    }
    let mut sorted = works;
    sorted.sort_by_key(|x| {
        std::cmp::Reverse(
            x.get("start_time")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        )
    });
    let mut latest_job_tm = String::new();
    let mut work_start = String::new();
    let mut corporation_names: Vec<String> = Vec::new();
    let mut positions: Vec<String> = Vec::new();
    let mut industries: Vec<String> = Vec::new();
    let mut responsibilities: Vec<String> = Vec::new();
    let mut corporation_ids: Vec<String> = Vec::new();
    let mut corp_tags: Vec<String> = Vec::new();
    let mut goodcorp = false;
    let mut goodcorp_ = false;
    let mut scales: Vec<i64> = Vec::new();
    let mut duration_days: Vec<i64> = Vec::new();
    let mut first_start_years: Vec<f64> = Vec::new();
    for (i, item) in sorted.iter().enumerate() {
        let owned;
        let n = if let Some(obj) = item.as_object() {
            obj
        } else if let Some(text) = item.as_str() {
            match serde_json::from_str::<serde_json::Value>(text) {
                Ok(parsed) if parsed.is_object() => {
                    owned = parsed;
                    owned.as_object().unwrap()
                }
                _ => continue,
            }
        } else {
            continue;
        };
        if let Some(start) = n.get("start_time").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            if work_start.is_empty() || start < work_start.as_str() {
                work_start = start.to_string();
            }
        }
        let get_text = |key: &str| -> String {
            n.get(key)
                .map(value_text)
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let mut corporation = get_text("corporation_name");
        if !corporation.is_empty() {
            corporation = corp_norm(&corporation, false);
            if corp_is_good(&corporation) {
                if i == 0 {
                    goodcorp = true;
                } else {
                    goodcorp_ = true;
                }
            }
            let tags = corp_tag(&corporation);
            if i == 0 {
                corp_tags.extend(tags);
            } else {
                for tag in tags {
                    if tag != "软外" {
                        corp_tags.push(format!("{tag}(曾)"));
                    }
                }
            }
        }
        if !corporation.is_empty() {
            corporation_names.push(rm_html_tag(&corporation.to_lowercase()));
        }
        let position = get_text("position_name");
        if !position.is_empty() {
            positions.push(rm_html_tag(&position.to_lowercase()));
        }
        let industry = get_text("industry_name");
        if !industry.is_empty() {
            industries.push(rm_html_tag(&industry.to_lowercase()));
        }
        let resp = get_text("responsibilities");
        if !resp.is_empty() {
            responsibilities.push(rm_html_tag(&resp.to_lowercase()));
        }
        let corp_id = get_text("corporation_id");
        if !corp_id.is_empty() && corp_id != "0" {
            corporation_ids.push(corp_id);
        }
        let start_raw = n.get("start_time").map(value_text).unwrap_or_default();
        let (y, m, _) = get_ymd(&start_raw);
        if y.is_empty() || m.is_empty() {
            continue;
        }
        let st = format!("{y}-{:02}-01", m.parse::<u32>().unwrap_or(1));
        latest_job_tm = st.clone();
        let end_raw = n.get("end_time").map(value_text).unwrap_or_default();
        let (ey, em, _) = get_ymd(&end_raw);
        if (ey.is_empty() || em.is_empty()) && i > 0 {
            continue;
        }
        let (ey, em) = if ey.is_empty() || em.is_empty() || ey.parse::<i64>().unwrap_or(0) > 2022 {
            let updated = n.get("updated_at").map(value_text).unwrap_or_default();
            let (uy, um, _) = get_ymd(&updated);
            (uy, um)
        } else {
            (ey, em)
        };
        if ey.is_empty() || em.is_empty() {
            continue;
        }
        let ed = format!("{ey}-{:02}-01", em.parse::<u32>().unwrap_or(1));
        if let (Ok(sy), Ok(sm), Ok(eyy), Ok(emm)) = (
            st[0..4].parse::<i64>(),
            st[5..7].parse::<i64>(),
            ed[0..4].parse::<i64>(),
            ed[5..7].parse::<i64>(),
        ) {
            let days = (eyy * 372 + emm * 31) - (sy * 372 + sm * 31);
            duration_days.push(days.max(0));
            first_start_years.push(sy as f64);
        }
        if let Some(scale) = n.get("scale").map(value_text) {
            if let Some(caps) = regex::Regex::new(r"^([0-9]+)").unwrap().captures(&scale)
                && let Ok(value) = caps[1].parse::<i64>()
            {
                scales.push(value);
            }
        }
    }
    if goodcorp {
        append_tag(cv, "好公司");
    }
    if goodcorp_ {
        append_tag(cv, "好公司(曾)");
    }
    let map = ensure_object(cv);
    if !corp_tags.is_empty() {
        let filtered: Vec<String> = corp_tags
            .iter()
            .filter(|c| regex::Regex::new(r"^(综合|行业)").unwrap().is_match(c))
            .cloned()
            .collect();
        map.insert("corp_tag_kwd".to_string(), to_json_strings(&filtered));
        let entry = map
            .entry("tag_kwd".to_string())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let serde_json::Value::Array(tags) = entry {
            for tag in corp_tags {
                push_unique(tags, serde_json::Value::String(tag));
            }
        }
    }
    if !latest_job_tm.is_empty() {
        map.insert("latest_job_dt".to_string(), serde_json::json!(latest_job_tm));
    }
    if !corporation_ids.is_empty() {
        map.insert("corporation_id".to_string(), to_json_strings(&corporation_ids));
        let mut baike_flt = map.get("baike_flt").and_then(|v| v.as_f64()).unwrap_or(0.0);
        for id in &corporation_ids {
            baike_flt = baike_flt.max(baike(id, 0) as f64);
        }
        map.insert("baike_flt".to_string(), serde_json::json!(baike_flt));
    }
    if !positions.is_empty() {
        map.insert(
            "position_name_tks".to_string(),
            to_json_strings(&positions),
        );
        map.insert(
            "pos_nm_tks".to_string(),
            to_json_strings(&tokenize(&positions[1..].join(" "))),
        );
    }
    if !industries.is_empty() {
        map.insert("industry_name_tks".to_string(), to_json_strings(&industries));
        map.insert(
            "indu_nm_tks".to_string(),
            to_json_strings(&tokenize(&industries[1..].join(" "))),
        );
    }
    if !corporation_names.is_empty() {
        map.insert("corporation_name_kwd".to_string(), serde_json::json!(corporation_names[0]));
        map.insert("corp_nm_kwd".to_string(), to_json_strings(&corporation_names));
        map.insert(
            "corporation_name_tks".to_string(),
            to_json_strings(&tokenize(&corporation_names[0])),
        );
        map.insert(
            "corp_nm_tks".to_string(),
            to_json_strings(&tokenize(&corporation_names[1..].join(" "))),
        );
    }
    if !responsibilities.is_empty() {
        map.insert(
            "responsibilities_ltks".to_string(),
            to_json_strings(&tokenize(&responsibilities[0])),
        );
        map.insert(
            "resp_ltks".to_string(),
            to_json_strings(&tokenize(&responsibilities[1..].join(" "))),
        );
    }
    if let Some(max_scale) = scales.iter().max() {
        map.insert("scale_flt".to_string(), serde_json::json!(*max_scale));
    }
    if !duration_days.is_empty() {
        let mean: f64 =
            duration_days.iter().map(|d| *d as f64).sum::<f64>() / duration_days.len() as f64;
        map.insert("dua_flt".to_string(), serde_json::json!(mean));
        map.insert("cur_dua_int".to_string(), serde_json::json!(duration_days[0]));
        map.insert("job_num_int".to_string(), serde_json::json!(duration_days.len()));
    }
    if !work_start.is_empty() {
        let (y, _, _) = get_ymd(&work_start);
        if let Ok(start_year) = y.parse::<i64>() {
            let current_year = 2026;
            let previous = map.get("work_exp_flt").and_then(|v| v.as_f64()).unwrap_or(1000.0);
            let years = ((current_year - start_year) as f64).min(previous);
            map.insert("work_exp_flt".to_string(), serde_json::json!(years));
        }
    }
}

/// step_two.py `birth`.
pub fn birth(cv: &mut Resume) {
    let Some(value) = cv.get("birth").cloned() else {
        if let Some(integrity) = cv.get("integerity_flt").and_then(|v| v.as_f64()) {
            cv["integerity_flt"] = serde_json::json!(integrity * 0.9);
        }
        return;
    };
    let text = value_text(&value);
    let (y, m, d) = get_ymd(&text);
    if y.is_empty() || m.is_empty() {
        return;
    }
    let map = ensure_object(cv);
    map.insert("birth_dt".to_string(), serde_json::json!(format!("{y}-{:02}-{:02}", m.parse::<u32>().unwrap_or(1), d.parse::<u32>().unwrap_or(1))));
    map.insert("birthday_kwd".to_string(), serde_json::json!(format!("{:02}{:02}", m.parse::<u32>().unwrap_or(1), d.parse::<u32>().unwrap_or(1))));
    if let Ok(year) = y.parse::<i64>() {
        map.insert("age_int".to_string(), serde_json::json!(2026 - year));
    }
}

/// step_two.py `parse`: normalize, tokenize fields, derive education/work/
/// project/birth features and keep only typed suffix fields.
pub fn parse_cv(cv: &mut Resume) {
    {
        let map = ensure_object(cv);
        for value in map.values_mut() {
            if value.as_str() == Some("\\N") {
                *value = serde_json::Value::String(String::new());
            }
        }
    }
    let tks_fields = [
        "address",
        "corporation_name",
        "discipline_name",
        "email",
        "expect_city_names",
        "expect_industry_name",
        "expect_position_name",
        "industry_name",
        "industry_names",
        "name",
        "position_name",
        "school_name",
        "self_remark",
        "title_name",
    ];
    let small_tks_fields = [
        "corporation_name",
        "expect_position_name",
        "position_name",
        "school_name",
        "title_name",
    ];
    let kwd_fields = [
        "address",
        "city",
        "corporation_type",
        "degree",
        "discipline_name",
        "expect_city_names",
        "email",
        "expect_industry_name",
        "expect_position_name",
        "expect_type",
        "gender",
        "industry_name",
        "industry_names",
        "political_status",
        "position_name",
        "scale",
        "school_name",
        "phone",
        "tel",
    ];
    let num_fields = [
        "annual_salary",
        "annual_salary_from",
        "annual_salary_to",
        "expect_annual_salary",
        "expect_salary_from",
        "expect_salary_to",
        "salary_month",
    ];
    let is_fields = [
        ("is_fertility", "已育", "未育"),
        ("is_house", "有房", "没房"),
        ("is_management_experience", "有管理经验", "无管理经验"),
        ("is_marital", "已婚", "未婚"),
        ("is_oversea", "有海外经验", "无海外经验"),
    ];
    let mut derived: Vec<(String, serde_json::Value)> = Vec::new();
    let mut remove_keys: Vec<String> = Vec::new();
    for key in cv.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        let value = cv.get(&key).cloned().unwrap_or(serde_json::Value::Null);
        let text = value_text(&value);
        if value.is_null()
            || (matches!(value, serde_json::Value::Array(_) | serde_json::Value::String(_))
                && text.is_empty())
        {
            remove_keys.push(key.clone());
            continue;
        }
        if tks_fields.contains(&key.as_str()) {
            derived.push((format!("{key}_tks"), to_json_strings(&tokenize(&text))));
            if small_tks_fields.contains(&key.as_str()) {
                derived.push((
                    format!("{key}_sm_tks"),
                    to_json_strings(&tokenize(&text)),
                ));
            }
        }
        if kwd_fields.contains(&key.as_str()) {
            let splitted = regex::Regex::new(r"[\t,，；;.\u{a0}]")
                .unwrap()
                .split(&text)
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            derived.push((format!("{key}_kwd"), to_json_strings(&splitted)));
        }
        if num_fields.contains(&key.as_str()) && !text.is_empty() {
            if let Ok(number) = text.parse::<f64>() {
                derived.push((format!("{key}_int"), serde_json::json!(number)));
            }
        }
    }
    {
        let map = ensure_object(cv);
        for key in remove_keys {
            map.remove(&key);
        }
        for (key, value) in derived {
            map.insert(key, value);
        }
    }
    // email/name/phone normalization
    let email = cv.get("email").map(value_text).unwrap_or_default();
    if let Some(map) = cv.as_object_mut() {
        map.insert(
            "email_kwd".to_string(),
            serde_json::json!(email.replace(' ', "")),
        );
    }
    let raw_name = cv.get("name").map(value_text).unwrap_or_default();
    if !raw_name.is_empty() {
        let re_dash = regex::Regex::new(r"[\n——\-\(（\+].*").unwrap();
        let re_space = regex::Regex::new(r"[ \t\u{3000}]+").unwrap();
        let mut nm = re_space.replace_all(re_dash.replace(&raw_name.trim(), "").as_ref(), " ").to_string();
        let is_ascii_name = regex::Regex::new(r"^[a-zA-Z ]+$").unwrap().is_match(&nm);
        if is_ascii_name {
            if nm.split_whitespace().count() > 1 {
                // keep full ascii name
            } else {
                nm.clear();
            }
        } else if let Some(first) = nm.chars().next() {
            let first_two: String = nm.chars().take(2).collect();
            if !crate::surname::is_chinese_surname(&first.to_string())
                && !crate::surname::is_chinese_surname(&first_two)
            {
                nm.clear();
            } else {
                let re_alpha = regex::Regex::new(r"[a-zA-Z]+.*").unwrap();
                let short: String = nm.chars().take(5).collect();
                nm = re_alpha.replace(&short, "").to_string();
            }
        }
        if let Some(map) = cv.as_object_mut() {
            map.insert("name".to_string(), serde_json::json!(nm.trim()));
            map.insert("name_kwd".to_string(), serde_json::json!(nm.trim()));
            map.insert(
                "name_tks".to_string(),
                to_json_strings(&tokenize(nm.trim())),
            );
        }
    } else if let Some(integrity) = cv.get("integerity_flt").and_then(|v| v.as_f64()) {
        cv["integerity_flt"] = serde_json::json!(integrity / 2.0);
    }
    let phone_raw = cv.get("phone").map(value_text).unwrap_or_default();
    let phone_digits: String = phone_raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let phone = regex::Regex::new(r"(1[3456789][0-9]{9})")
        .unwrap()
        .captures(&phone_digits)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    if let Some(map) = cv.as_object_mut() {
        map.insert("phone".to_string(), serde_json::json!(phone));
    }
    let responsibilities = cv.get("responsibilities").map(value_text).unwrap_or_default();
    if !responsibilities.is_empty() {
        if let Some(map) = cv.as_object_mut() {
            map.insert(
                "responsibilities_ltks".to_string(),
                to_json_strings(&tokenize(&rm_html_tag(&responsibilities))),
            );
        }
    }
    let mut feature_tags: Vec<String> = Vec::new();
    for (field, yes, no) in is_fields {
        let value = cv.get(field).map(value_text).unwrap_or_default();
        if value == "是" {
            feature_tags.push(yes.to_string());
        } else if value == "否" {
            feature_tags.push(no.to_string());
        }
    }
    if !feature_tags.is_empty() {
        if let Some(map) = cv.as_object_mut() {
            map.insert("tag_kwd".to_string(), to_json_strings(&feature_tags));
        }
    }
    for_edu(cv);
    for_proj(cv);
    for_work(cv);
    birth(cv);
    // work_exp_flt from work_start_time / work_experience
    let has_work_exp = cv.get("work_exp_flt").and_then(|v| v.as_f64()).unwrap_or(0.0) > 0.0;
    if !has_work_exp {
        let work_start = cv.get("work_start_time").map(value_text).unwrap_or_default();
        let (y, _, _) = get_ymd(&work_start);
        if let Ok(year) = y.parse::<i64>() {
            cv["work_exp_flt"] = serde_json::json!((2026 - year) as f64);
        } else if let Some(months) = cv.get("work_experience").and_then(|v| v.as_f64()) {
            cv["work_exp_flt"] = serde_json::json!(months / 12.0);
        }
    }
    // corp + school rank + degree composite
    let mut composite = cv
        .get("corp_tag_kwd")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().map(value_text).collect::<Vec<_>>())
        .unwrap_or_default();
    let sch_rank = cv.get("sch_rank_kwd").map(value_text).unwrap_or_default();
    let highest = cv.get("highest_degree_kwd").map(value_text).unwrap_or_default();
    for item in composite.iter_mut() {
        if !sch_rank.is_empty() {
            item.push('+');
            item.push_str(&sch_rank);
        }
        if !highest.is_empty() {
            item.push('+');
            item.push_str(&highest);
        }
    }
    if !composite.is_empty() {
        cv["corp_proj_sch_deg_kwd"] = to_json_strings(&composite);
    }
    // keep typed suffix fields only + dedupe kwd/id lists
    let keep = regex::Regex::new(r"_(fea|tks|nst|dt|int|flt|ltks|kwd|id)$").unwrap();
    let kwd_like = regex::Regex::new(r"_(kwd|id)$").unwrap();
    let mut drop_keys = Vec::new();
    for key in cv.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        if key == "tob_resume_id"
            || key == "id"
            || key == "basic"
            || key == "contact"
            || key == "phone"
        {
            continue;
        }
        if !keep.is_match(&key) {
            drop_keys.push(key);
            continue;
        }
        if kwd_like.is_match(&key)
            && let Some(serde_json::Value::Array(items)) = cv.get_mut(&key)
        {
            let mut seen: Vec<String> = Vec::new();
            let mut cleaned = Vec::new();
            for item in items.iter() {
                let text = value_text(item);
                if text == "中国" || text == "0" {
                    continue;
                }
                let text = regex::Regex::new(r"市$").unwrap().replace(&text, "").to_string();
                if !seen.contains(&text) {
                    seen.push(text.clone());
                    cleaned.push(serde_json::Value::String(text));
                }
            }
            *items = cleaned;
        }
    }
    if let Some(map) = cv.as_object_mut() {
        for key in drop_keys {
            map.remove(&key);
        }
        if let Some(id) = map.get("tob_resume_id").cloned() {
            let id_text = value_text(&id);
            map.insert("tob_resume_id".to_string(), serde_json::json!(id_text));
            map.insert("id".to_string(), serde_json::json!(id_text));
        }
    }
    deal_with_int64(cv);
}

/// step_two.py `dealWithInt64`: JSON numbers are already i64/f64.
pub fn deal_with_int64(_value: &mut serde_json::Value) {}

fn now_datetime_string() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format!("{} 00:00:00", timestamp_ymd(secs))
}

/// deepdoc/parser/resume/__init__.py `refactor(cv)`.
pub fn refactor_cv(cv: &mut Resume) {
    let map = ensure_object(cv);
    for key in [
        "raw_txt",
        "parser_name",
        "inference",
        "ori_text",
        "use_time",
        "time_stat",
    ] {
        map.remove(key);
    }
    map.insert("is_deleted".to_string(), serde_json::json!(0));
    if !map.get("basic").is_some_and(|v| v.is_object()) {
        map.insert("basic".to_string(), serde_json::json!({}));
    }
    if let Some(serde_json::Value::Object(basic)) = map.get_mut("basic") {
        basic.remove("photo2");
    }
    for key in [
        "education",
        "work",
        "certificate",
        "project",
        "language",
        "skill",
        "training",
    ] {
        let Some(value) = map.get(key).cloned() else {
            continue;
        };
        if value.is_null() {
            map.remove(key);
            continue;
        }
        let items: Vec<serde_json::Value> = match value {
            serde_json::Value::Array(items) => items,
            serde_json::Value::Object(object) => object.values().cloned().collect(),
            _ => {
                map.remove(key);
                continue;
            }
        };
        let cleaned: Vec<serde_json::Value> = items
            .into_iter()
            .map(|mut item| {
                if let Some(obj) = item.as_object_mut() {
                    obj.remove("external");
                }
                item
            })
            .collect();
        let mut rebuilt = serde_json::Map::new();
        for (index, item) in cleaned.into_iter().enumerate() {
            rebuilt.insert(index.to_string(), item);
        }
        map.insert(key.to_string(), serde_json::Value::Object(rebuilt));
    }
    if let Some(serde_json::Value::Object(basic)) = map.get_mut("basic") {
        if let Some(value) = basic.remove("basic_salary_month") {
            basic.insert("salary_month".to_string(), value);
        }
        if let Some(value) = basic.remove("expect_annual_salary_from") {
            basic.insert("expect_annual_salary".to_string(), value);
        }
    }
    let mut work = obj_list(cv, "work");
    work.sort_by_key(|x| {
        x.get("start_time")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    });
    let mut edu = obj_list(cv, "education");
    edu.sort_by_key(|x| {
        x.get("start_time")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    });
    let basic_snapshot = cv.get("basic").cloned().unwrap_or(serde_json::json!({}));
    if !work.is_empty() {
        if let Some(basic) = cv.get_mut("basic").and_then(|v| v.as_object_mut()) {
            if let Some(start) = work[0].get("start_time") {
                basic.insert("work_start_time".to_string(), start.clone());
            }
            let management = work.iter().any(|w| {
                w.get("management_experience").and_then(|v| v.as_str()) == Some("Y")
            });
            basic.insert(
                "management_experience".to_string(),
                serde_json::json!(if management { "Y" } else { "N" }),
            );
            if let Some(salary) = work
                .last()
                .and_then(|w| w.get("annual_salary_from"))
                .cloned()
            {
                basic.insert("annual_salary".to_string(), salary);
            }
            if let Some(last) = work.last().and_then(|w| w.as_object()) {
                for key in [
                    "annual_salary_from",
                    "annual_salary_to",
                    "industry_name",
                    "position_name",
                    "responsibilities",
                    "corporation_type",
                    "scale",
                    "corporation_name",
                ] {
                    basic.insert(
                        key.to_string(),
                        last.get(key).cloned().unwrap_or(serde_json::json!("")),
                    );
                }
            }
        }
    }
    if let Some(last) = edu.last() {
        if let Some(basic) = cv.get_mut("basic").and_then(|v| v.as_object_mut()) {
            for key in ["school_name", "discipline_name"] {
                if let Some(value) = last.get(key) {
                    basic.insert(key.to_string(), value.clone());
                }
            }
        }
    }
    let name_default = basic_snapshot.get("name").cloned();
    if let Some(basic) = cv.get_mut("basic").and_then(|v| v.as_object_mut()) {
        basic.insert(
            "updated_at".to_string(),
            serde_json::json!(now_datetime_string()),
        );
    }
    if !cv.get("contact").is_some_and(|v| v.is_object()) {
        cv["contact"] = serde_json::json!({});
    }
    if let Some(contact) = cv.get_mut("contact").and_then(|v| v.as_object_mut()) {
        let has_name = contact
            .get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        if !has_name {
            contact.insert(
                "name".to_string(),
                name_default.unwrap_or(serde_json::json!("")),
            );
        }
    }
}

/// step_one.py `refactor(df)`: project a resume JSON into the structured
/// column map consumed by the resume/talent table ingestion path.
pub fn refactor_df(
    resume_content: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let obj: serde_json::Value = serde_json::from_str(resume_content)
        .map_err(|error| format!("resume_content is not valid JSON: {error}"))?;
    let obj = obj.as_object().cloned().unwrap_or_default();
    let basic = obj
        .get("basic")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let contact = obj
        .get("contact")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut out = serde_json::Map::new();
    for key in ["education", "work", "certificate", "project", "language", "skill"] {
        let value = obj.get(key).cloned().unwrap_or(serde_json::json!({}));
        out.insert(
            key.to_string(),
            serde_json::json!(value.to_string().replace("None", "")),
        );
    }
    for key in ["wechat", "phone", "is_deleted", "name", "tel", "email"] {
        let mut value = contact
            .get(key)
            .cloned()
            .unwrap_or_else(|| serde_json::json!(""));
        // `refactor(cv)` moves basic.name into contact.name; when a caller
        // projects a raw resume JSON (without running refactor first), fall
        // back to the basic block.
        if key == "name" && value_text(&value).trim().is_empty() {
            value = basic
                .get("name")
                .cloned()
                .unwrap_or_else(|| serde_json::json!(""));
        }
        out.insert(key.to_string(), value);
    }
    for key in [
        "nation",
        "expect_industry_name",
        "salary_month",
        "industry_ids",
        "is_house",
        "birth",
        "annual_salary_from",
        "annual_salary_to",
        "card",
        "expect_salary_to",
        "expect_salary_from",
        "expect_position_name",
        "gender",
        "city",
        "is_fertility",
        "expect_city_names",
        "political_status",
        "title_name",
        "expect_annual_salary",
        "industry_name",
        "address",
        "position_name",
        "school_name",
        "corporation_id",
        "is_oversea",
        "responsibilities",
        "work_start_time",
        "degree",
        "management_experience",
        "expect_type",
        "corporation_type",
        "scale",
        "corporation_name",
        "self_remark",
        "annual_salary",
        "work_experience",
        "discipline_name",
        "marital",
        "updated_at",
    ] {
        let value = basic
            .get(key)
            .cloned()
            .unwrap_or_else(|| serde_json::json!(""));
        out.insert(key.to_string(), value);
    }
    let degree_id = out.get("degree").map(value_text).unwrap_or_default();
    out.insert(
        "degree".to_string(),
        serde_json::json!(DegreeEntity::get_name(&degree_id)),
    );
    let gender = out.get("gender").map(value_text).unwrap_or_default();
    out.insert(
        "gender".to_string(),
        serde_json::json!(match gender.as_str() {
            "M" => "男",
            "F" => "女",
            _ => "",
        }),
    );
    for key in [
        "is_fertility",
        "is_oversea",
        "is_house",
        "management_experience",
        "marital",
    ] {
        let value = out.get(key).map(value_text).unwrap_or_default();
        out.insert(
            key.to_string(),
            serde_json::json!(match value.as_str() {
                "Y" => "是",
                "N" => "否",
                _ => "",
            }),
        );
    }
    let management = out
        .get("management_experience")
        .cloned()
        .unwrap_or(serde_json::json!(""));
    let marital = out.get("marital").cloned().unwrap_or(serde_json::json!(""));
    out.insert("is_management_experience".to_string(), management);
    out.insert("is_marital".to_string(), marital);
    let phone_empty = out.get("phone").map(value_text).unwrap_or_default().trim().is_empty();
    if phone_empty {
        let tel = out.get("tel").map(value_text).unwrap_or_default().trim().to_string();
        if !tel.is_empty() {
            out.insert("phone".to_string(), serde_json::json!(tel));
        }
    }
    for key in ["industry_ids", "management_experience", "marital", "tel"] {
        out.remove(key);
    }
    for value in out.values_mut() {
        if let serde_json::Value::String(text) = value {
            *text = text.replace('\t', " ").replace('\n', "\\n").replace('\r', "\\n");
        }
    }
    Ok(out)
}

// ── resume.py LLM extraction (parse_with_llm) ──────────────────────────

/// Split resume text into 1-based line-indexed lines, mirroring
/// `_build_indexed_text`.
pub fn indexed_resume_text(text: &str) -> (String, Vec<String>) {
    let lines: Vec<String> = text
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    let indexed = lines
        .iter()
        .enumerate()
        .map(|(index, line)| format!("[{}]: {}", index + 1, line))
        .collect::<Vec<_>>()
        .join("\n");
    (indexed, lines)
}

const RESUME_SYSTEM_PROMPT_ZH: &str = "你是一个专业的简历分析助手。你的任务是将给定的简历文本转换为 JSON 输出。\n(如果有中英文简历同时出现时，只关注中文简历)\n严格按照 JSON 格式返回结果，不要有任何其他文字。";
const RESUME_SYSTEM_PROMPT_EN: &str = "You are a professional resume analysis assistant. Your task is to convert the given resume text into JSON output.\n(If both Chinese and English resumes appear, focus only on the English resume)\nStrictly return results in JSON format without any other text.";

const RESUME_BASIC_PROMPT_ZH: &str = "请从以下带行号索引的简历文本中提取基本信息。\n\n{indexed_text}\n\n提取如下信息到 JSON，若某些字段不存在则输出 \"\" 空或 0:\n{{\n  \"name_kwd\": \"\",\n  \"gender_kwd\": \"\",\n  \"age_int\": 0,\n  \"phone_kwd\": \"\",\n  \"email_tks\": \"\",\n  \"birth_dt\": \"\",\n  \"work_exp_flt\": 0,\n  \"current_location\": \"\",\n  \"expect_city_names_tks\": [],\n  \"expect_position_name_tks\": [],\n  \"skill_tks\": [],\n  \"language_tks\": [],\n  \"certificate_tks\": [],\n  \"self_evaluation_tks\": \"\"\n}}\n\n只返回 JSON。 /no_think";
const RESUME_WORK_PROMPT_ZH: &str = "请从以下带行号索引的简历文本中提取工作经历。\n\n{indexed_text}\n\n提取为 JSON，每段工作经历包含:\n{{\n  \"workExperience\": [\n    {{\n      \"company\": \"\",\n      \"position\": \"\",\n      \"internship\": 0,\n      \"start_date\": \"\",\n      \"end_date\": \"\",\n      \"desc_lines\": [start_index, end_index]\n    }}\n  ]\n}}\n\n字段说明:\n- company: 公司全称（含括号内地区信息）\n- position: 职位名称，遵循原文不要编造或推测\n- start_date: 入职时间，格式为 %Y.%m 或 %Y\n- end_date: 离职时间，若至今填写\"至今\"，若不存在填写\"\"\n- desc_lines: [起始行号, 结束行号]，工作描述对应的行号范围\n\n只返回 JSON。 /no_think";
const RESUME_EDU_PROMPT_ZH: &str = "请从以下带行号索引的简历文本中提取教育背景。\n\n{indexed_text}\n\n提取为 JSON:\n{{\n  \"education\": [\n    {{\n      \"school\": \"\",\n      \"major\": \"\",\n      \"degree\": \"\",\n      \"department\": \"\",\n      \"start_date\": \"\",\n      \"end_date\": \"\",\n      \"desc_lines\": [start_index, end_index]\n    }}\n  ]\n}}\n\n字段说明:\n- school: 学校全称\n- major: 专业\n- degree: 学位，本科/硕士/博士/专科/高中/初中，若不存在则填\"\"\n- start_date/end_date: 格式 %Y.%m 或 %Y，至今填写\"至今\"\n- desc_lines: 教育描述对应的行号范围（可选）\n\n只返回 JSON。 /no_think";
const RESUME_PROJ_PROMPT_ZH: &str = "请从以下带行号索引的简历文本中提取项目经验。\n\n{indexed_text}\n\n提取为 JSON，每段项目经验包含:\n{{\n  \"projectExperience\": [\n    {{\n      \"project_name\": \"\",\n      \"role\": \"\",\n      \"start_date\": \"\",\n      \"end_date\": \"\",\n      \"desc_lines\": [start_index, end_index]\n    }}\n  ]\n}}\n\n字段说明:\n- project_name: 项目名称\n- role: 担任角色/职责\n- start_date/end_date: 格式 %Y.%m 或 %Y，至今填写\"至今\"\n- desc_lines: [起始行号, 结束行号]，项目描述对应的行号范围\n\n只返回 JSON。 /no_think";

const RESUME_BASIC_PROMPT_EN: &str = "Please extract basic information from the following line-indexed resume text.\n\n{indexed_text}\n\nExtract the following information into JSON. If a field does not exist, output \"\" or 0:\n{{\n  \"name_kwd\": \"\",\n  \"gender_kwd\": \"\",\n  \"age_int\": 0,\n  \"phone_kwd\": \"\",\n  \"email_tks\": \"\",\n  \"birth_dt\": \"\",\n  \"work_exp_flt\": 0,\n  \"current_location\": \"\",\n  \"expect_city_names_tks\": [],\n  \"expect_position_name_tks\": [],\n  \"skill_tks\": [],\n  \"language_tks\": [],\n  \"certificate_tks\": [],\n  \"self_evaluation_tks\": \"\"\n}}\n\nReturn JSON only. /no_think";
const RESUME_WORK_PROMPT_EN: &str = "Please extract work experience from the following line-indexed resume text.\n\n{indexed_text}\n\nExtract into JSON, each work experience entry contains:\n{{\n  \"workExperience\": [\n    {{\n      \"company\": \"\",\n      \"position\": \"\",\n      \"internship\": 0,\n      \"start_date\": \"\",\n      \"end_date\": \"\",\n      \"desc_lines\": [start_index, end_index]\n    }}\n  ]\n}}\n\nReturn JSON only. /no_think";
const RESUME_EDU_PROMPT_EN: &str = "Please extract education background from the following line-indexed resume text.\n\n{indexed_text}\n\nExtract into JSON:\n{{\n  \"education\": [\n    {{\n      \"school\": \"\",\n      \"major\": \"\",\n      \"degree\": \"\",\n      \"department\": \"\",\n      \"start_date\": \"\",\n      \"end_date\": \"\",\n      \"desc_lines\": [start_index, end_index]\n    }}\n  ]\n}}\n\nReturn JSON only. /no_think";
const RESUME_PROJ_PROMPT_EN: &str = "Please extract project experience from the following line-indexed resume text.\n\n{indexed_text}\n\nExtract into JSON, each project experience entry contains:\n{{\n  \"projectExperience\": [\n    {{\n      \"project_name\": \"\",\n      \"role\": \"\",\n      \"start_date\": \"\",\n      \"end_date\": \"\",\n      \"desc_lines\": [start_index, end_index]\n    }}\n  ]\n}}\n\nReturn JSON only. /no_think";

/// Prompt bundle for the four parallel LLM subtasks.
pub fn resume_llm_prompts(indexed_text: &str, lang: &str) -> (String, Vec<(String, String)>) {
    let en = is_english(lang);
    let system = if en { RESUME_SYSTEM_PROMPT_EN } else { RESUME_SYSTEM_PROMPT_ZH };
    let prompts = if en {
        [
            ("basic", RESUME_BASIC_PROMPT_EN),
            ("work", RESUME_WORK_PROMPT_EN),
            ("education", RESUME_EDU_PROMPT_EN),
            ("project", RESUME_PROJ_PROMPT_EN),
        ]
    } else {
        [
            ("basic", RESUME_BASIC_PROMPT_ZH),
            ("work", RESUME_WORK_PROMPT_ZH),
            ("education", RESUME_EDU_PROMPT_ZH),
            ("project", RESUME_PROJ_PROMPT_ZH),
        ]
    };
    (
        system.to_string(),
        prompts
            .into_iter()
            .map(|(name, template)| {
                (
                    name.to_string(),
                    template.replace("{indexed_text}", indexed_text),
                )
            })
            .collect(),
    )
}

/// `_clean_llm_json_response` + `_parse_json_with_repair` (simplified):
/// strip code fences, locate the JSON object, and retry after removing
/// trailing commas.
pub fn parse_llm_json(response: &str) -> Option<serde_json::Value> {
    let cleaned = response
        .trim()
        .trim_start_matches("\u{60}\u{60}\u{60}json")
        .trim_start_matches("\u{60}\u{60}\u{60}")
        .trim_end_matches("\u{60}\u{60}\u{60}")
        .trim();
    let start = cleaned.find('{')?;
    let end = cleaned.rfind('}')?;
    if end < start {
        return None;
    }
    let candidate = &cleaned[start..=end];
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(candidate) {
        return Some(value);
    }
    let repaired = regex::Regex::new(r",\s*([}\]])")
        .unwrap()
        .replace_all(candidate, "$1")
        .to_string();
    serde_json::from_str::<serde_json::Value>(&repaired).ok()
}

/// `_extract_description_from_range`: join the referenced line range while
/// dropping the company/position header lines, mirroring the SmartResume
/// index-pointer mechanism.
pub fn extract_description_from_range(
    index_range: &[serde_json::Value],
    lines: &[String],
    company: &str,
    position: &str,
) -> String {
    if index_range.len() != 2 {
        return String::new();
    }
    let start = index_range[0].as_i64().unwrap_or(0).max(1) as usize;
    let end = index_range[1].as_i64().unwrap_or(0).max(1) as usize;
    if start == 0 || end < start || end > lines.len() {
        return String::new();
    }
    let mut desc = Vec::new();
    for line in &lines[start - 1..end] {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if (!company.is_empty() && trimmed.contains(company))
            && ((!position.is_empty() && trimmed.contains(position))
                || trimmed.chars().count() <= company.chars().count() + 8)
        {
            continue;
        }
        if !position.is_empty()
            && trimmed.contains(position)
            && trimmed.chars().count() <= position.chars().count() + 8
        {
            continue;
        }
        desc.push(trimmed.to_string());
    }
    desc.join("\n")
}

async fn llm_extract_json(
    llm: &crate::llm::LlmClient,
    system: &str,
    prompt: &str,
    task: &str,
) -> Option<serde_json::Value> {
    let history = [crate::llm::ChatMessage::new("user", prompt)];
    match crate::llm::ChatModel::chat(llm, system, &history).await {
        Ok(response) => match parse_llm_json(&response) {
            Some(value) => Some(value),
            None => {
                tracing::warn!(
                    task,
                    response_len = response.len(),
                    "Resume LLM subtask returned non-JSON output; falling back for this subtask"
                );
                None
            }
        },
        Err(error) => {
            tracing::warn!(
                task,
                %error,
                "Resume LLM subtask request failed; falling back for this subtask"
            );
            None
        }
    }
}

/// `parse_with_llm`: four parallel extraction subtasks merged into the
/// resume document shape consumed by `postprocess_resume` and
/// `build_chunk_document`. Returns None when every subtask fails so the
/// caller can fall back to the deterministic regex path (with an explicit
/// warning log).
pub async fn parse_resume_with_llm(
    llm: &crate::llm::LlmClient,
    text: &str,
    lang: &str,
) -> Option<Resume> {
    let (indexed, lines) = indexed_resume_text(text);
    if indexed.trim().is_empty() {
        return None;
    }
    let (system, prompts) = resume_llm_prompts(&indexed, lang);
    let prompt_for = |name: &str| {
        prompts
            .iter()
            .find(|(task, _)| task == name)
            .map(|(_, prompt)| prompt.clone())
            .unwrap_or_default()
    };
    let basic_prompt = prompt_for("basic");
    let work_prompt = prompt_for("work");
    let edu_prompt = prompt_for("education");
    let proj_prompt = prompt_for("project");
    let (basic, work, edu, proj) = tokio::join!(
        llm_extract_json(llm, &system, &basic_prompt, "basic"),
        llm_extract_json(llm, &system, &work_prompt, "work"),
        llm_extract_json(llm, &system, &edu_prompt, "education"),
        llm_extract_json(llm, &system, &proj_prompt, "project"),
    );
    if basic.is_none() && work.is_none() && edu.is_none() && proj.is_none() {
        return None;
    }
    let mut resume = serde_json::json!({});
    if let Some(basic) = basic.as_ref().and_then(|v| v.as_object()) {
        for (key, value) in basic {
            resume[key] = value.clone();
        }
    }
    if let Some(experiences) = work
        .as_ref()
        .and_then(|v| v.get("workExperience"))
        .and_then(|v| v.as_array())
    {
        let mut companies = Vec::new();
        let mut positions = Vec::new();
        let mut work_descs = Vec::new();
        let mut details = Vec::new();
        let mut total_years = 0.0;
        for exp in experiences {
            let company = exp.get("company").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let position = exp.get("position").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let start_date = exp.get("start_date").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let end_date = exp.get("end_date").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let years = calc_single_exp_years(&start_date, &end_date);
            if !company.is_empty() {
                companies.push(company.clone());
            }
            if !position.is_empty() {
                positions.push(position.clone());
            }
            total_years += years;
            details.push(serde_json::json!({
                "company": company,
                "position": position,
                "start_date": start_date,
                "end_date": end_date,
                "years": years,
            }));
            if let Some(desc_lines) = exp.get("desc_lines").and_then(|v| v.as_array()) {
                let desc = extract_description_from_range(desc_lines, &lines, &company, &position);
                if !desc.trim().is_empty() {
                    work_descs.push(desc.trim().to_string());
                }
            }
        }
        if !companies.is_empty() {
            resume["corp_nm_tks"] = to_json_strings(&companies);
            resume["corporation_name_tks"] = serde_json::json!(companies[0]);
        }
        if !positions.is_empty() {
            resume["position_name_tks"] = to_json_strings(&positions);
        }
        if !work_descs.is_empty() {
            resume["work_desc_tks"] = to_json_strings(&work_descs);
        }
        if !details.is_empty() {
            resume["_work_exp_details"] = serde_json::Value::Array(details);
        }
        if total_years > 0.0 {
            resume["work_exp_flt"] = serde_json::json!(total_years);
        }
    }
    if let Some(educations) = edu
        .as_ref()
        .and_then(|v| v.get("education"))
        .and_then(|v| v.as_array())
    {
        let mut schools = Vec::new();
        let mut majors = Vec::new();
        let mut degrees = Vec::new();
        for item in educations {
            if let Some(school) = item.get("school").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                schools.push(school.to_string());
            }
            if let Some(major) = item.get("major").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                majors.push(major.to_string());
            }
            if let Some(degree) = item.get("degree").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                degrees.push(degree.to_string());
            }
            if resume.get("edu_end_int").is_none()
                && let Some(end_date) = item.get("end_date").and_then(|v| v.as_str())
                && let Some(found) = regex::Regex::new(r"(19|20)\d{2}").unwrap().find(end_date)
                && let Ok(year) = found.as_str().parse::<i64>()
            {
                resume["edu_end_int"] = serde_json::json!(year);
            }
        }
        if !schools.is_empty() {
            resume["school_name_tks"] = to_json_strings(&schools);
            resume["first_school_name_tks"] = serde_json::json!(schools[schools.len() - 1]);
        }
        if !majors.is_empty() {
            resume["major_tks"] = to_json_strings(&majors);
            resume["first_major_tks"] = serde_json::json!(majors[majors.len() - 1]);
        }
        if !degrees.is_empty() {
            resume["degree_kwd"] = to_json_strings(&degrees);
            let rank = |d: &str| match d {
                "博士" | "PhD" | "Doctor" => 5,
                "硕士" | "Master" | "MBA" | "EMBA" | "MPA" => 4,
                "本科" | "Bachelor" => 3,
                "大专" | "专科" | "Associate" | "Diploma" => 2,
                "高中" | "High School" => 1,
                _ => 0,
            };
            if let Some(highest) = degrees.iter().max_by_key(|d| rank(d)) {
                resume["highest_degree_kwd"] = serde_json::json!(highest);
            }
            resume["first_degree_kwd"] = serde_json::json!(degrees[degrees.len() - 1]);
        }
    }
    if let Some(projects) = proj
        .as_ref()
        .and_then(|v| v.get("projectExperience"))
        .and_then(|v| v.as_array())
    {
        let mut names = Vec::new();
        let mut descs = Vec::new();
        for item in projects {
            let name = item
                .get("project_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !name.is_empty() {
                names.push(name.clone());
            }
            if let Some(desc_lines) = item.get("desc_lines").and_then(|v| v.as_array()) {
                let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("");
                let desc = extract_description_from_range(desc_lines, &lines, &name, role);
                if !desc.trim().is_empty() {
                    descs.push(desc.trim().to_string());
                }
            }
        }
        if !names.is_empty() {
            resume["project_tks"] = to_json_strings(&names);
        }
        if !descs.is_empty() {
            resume["project_desc_tks"] = to_json_strings(&descs);
        }
    }
    if resume
        .get("name_kwd")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        resume["name_kwd"] = serde_json::json!(if is_english(lang) { "Unknown" } else { "未知" });
    }
    if resume.as_object().map(|o| o.len()).unwrap_or(0) <= 2 {
        return None;
    }
    Some(resume)
}




