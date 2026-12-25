//! Local rule-based POS / NER / dependency lexicons and relation tables.
//! Aligns with RAGFlow `rag/graphrag/ner/ner_extractor.py` +
//! `dep_relation_extractor.py` (spaCy label set, confidence tiers, verb relation
//! tables and multi-hop rules).

use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// `_SKIP_LABELS` — ordinals/cardinals are parsed but dropped from NER output.
pub const SKIP_SPACY_LABELS: [&str; 2] = ["ORDINAL", "CARDINAL"];
/// `_HIGH_CONF` — 0.85 tier.
pub const HIGH_CONF_LABELS: [&str; 5] = ["PERSON", "ORG", "GPE", "LOC", "DATE"];
/// `_MED_CONF` — 0.65 tier.
pub const MED_CONF_LABELS: [&str; 12] = [
    "PRODUCT", "EVENT", "WORK_OF_ART", "LAW", "LANGUAGE", "NORP", "MONEY", "TIME",
    "PERCENT", "FAC", "QUANTITY", "CARDINAL",
];

/// Complete spaCy -> app entity type mapping (upstream `ner/types.py`).
pub const SPACY_TO_APP_ENTITY_TYPE: [(&str, &str); 18] = [
    ("PERSON", "person"),
    ("ORG", "organization"),
    ("GPE", "geo"),
    ("LOC", "geo"),
    ("FAC", "geo"),
    ("EVENT", "event"),
    ("PRODUCT", "category"),
    ("WORK_OF_ART", "category"),
    ("LAW", "category"),
    ("LANGUAGE", "category"),
    ("NORP", "category"),
    ("MONEY", "category"),
    ("QUANTITY", "category"),
    ("TIME", "event"),
    ("DATE", "event"),
    ("PERCENT", "category"),
    ("CARDINAL", "category"),
    ("ORDINAL", "category"),
];

/// spaCy label -> app-level entity type (`SPACY_TO_APP_ENTITY_TYPE.get(label, "category")`).
pub fn spacy_to_app_entity_type(label: &str) -> &'static str {
    SPACY_TO_APP_ENTITY_TYPE
        .iter()
        .find(|(k, _)| *k == label)
        .map(|(_, v)| *v)
        .unwrap_or("category")
}

/// `_label_confidence` — confidence tiers by spaCy label.
pub fn label_confidence(label: &str) -> f32 {
    if HIGH_CONF_LABELS.contains(&label) {
        0.85
    } else if MED_CONF_LABELS.contains(&label) {
        0.65
    } else {
        0.50
    }
}

/// Local rule pipeline model identity (no spaCy model is bundled).
pub const LOCAL_MODEL_NAME: &str = "local-rules-v1";

/// Supported language codes mirroring upstream `_MODEL_MAP`.
pub const SUPPORTED_LANGUAGES: [&str; 7] = ["en", "zh", "de", "fr", "es", "pt", "ja"];

/// Normalize a configured language (e.g. "Chinese", "English") to an upstream
/// model code. Returns (code, recognized); unknown non-empty values fall back to
/// "en" and are logged by the caller.
pub fn normalize_language(raw: &str) -> (&'static str, bool) {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return ("en", true);
    }
    let code = match lower.as_str() {
        "en" | "english" | "英语" | "英文" => "en",
        "zh" | "zh-cn" | "zh_cn" | "chinese" | "中文" | "汉语" | "简体中文" | "繁体中文" => "zh",
        "de" | "german" | "德语" => "de",
        "fr" | "french" | "法语" => "fr",
        "es" | "spanish" | "西班牙语" => "es",
        "pt" | "portuguese" | "葡萄牙语" => "pt",
        "ja" | "japanese" | "日语" | "日本語" => "ja",
        _ => return ("en", false),
    };
    (code, true)
}

/// Detect language for a text: Chinese when CJK ideographs dominate Latin letters.
pub fn detect_language(text: &str) -> &'static str {
    let mut cjk = 0usize;
    let mut latin = 0usize;
    for c in text.chars() {
        if is_cjk(c) {
            cjk += 1;
        } else if c.is_ascii_alphabetic() {
            latin += 1;
        }
    }
    if cjk > 0 && cjk * 2 >= latin { "zh" } else { "en" }
}

/// CJK ideograph / kana predicate used by the rule tokenizer.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

// ── English closed-class POS ────────────────────────────────────

pub fn en_det(w: &str) -> bool {
    matches!(w, "the" | "a" | "an" | "this" | "that" | "these" | "those" | "my" | "your" | "his" | "her" | "its" | "our" | "their" | "each" | "every" | "some" | "any" | "no" | "all" | "both" | "either" | "neither" | "another" | "such" | "whose")
}

pub fn en_pron(w: &str) -> bool {
    matches!(w, "i" | "you" | "he" | "she" | "it" | "we" | "they" | "me" | "him" | "her" | "us" | "them" | "myself" | "yourself" | "himself" | "herself" | "itself" | "ourselves" | "themselves" | "who" | "whom" | "whose" | "which" | "what" | "that" | "one" | "ones")
}

pub fn en_adp(w: &str) -> bool {
    matches!(w, "in" | "on" | "at" | "by" | "for" | "from" | "to" | "of" | "with" | "about" | "as" | "into" | "over" | "after" | "before" | "between" | "under" | "during" | "since" | "until" | "through" | "against" | "among" | "within" | "without" | "across" | "behind" | "beyond" | "near" | "off" | "per" | "via" | "onto" | "upon" | "toward" | "towards" | "around" | "despite" | "except" | "inside" | "outside" | "throughout" | "including")
}

pub fn en_cconj(w: &str) -> bool {
    matches!(w, "and" | "or" | "but" | "nor" | "yet" | "so")
}

pub fn en_sconj(w: &str) -> bool {
    matches!(w, "because" | "although" | "though" | "while" | "if" | "unless" | "whereas" | "whether" | "than" | "when" | "where")
}

pub fn en_aux(w: &str) -> bool {
    matches!(w, "be" | "am" | "is" | "are" | "was" | "were" | "been" | "being" | "have" | "has" | "had" | "having" | "do" | "does" | "did" | "will" | "would" | "shall" | "should" | "can" | "could" | "may" | "might" | "must" | "ought")
}

pub fn en_part(w: &str) -> bool {
    matches!(w, "not" | "n't" | "never" | "to" | "'s" | "'re" | "'ll" | "'ve" | "'d")
}

pub fn en_adv(w: &str) -> bool {
    matches!(w, "very" | "also" | "just" | "only" | "now" | "then" | "here" | "there" | "well" | "more" | "most" | "too" | "often" | "always" | "already" | "still" | "soon" | "later" | "however" | "therefore" | "thus" | "away" | "back" | "up" | "down" | "out" | "again" | "further" | "once" | "ever" | "perhaps" | "actually" | "recently" | "never" | "rarely")
}

pub fn en_adj_word(w: &str) -> bool {
    if matches!(w, "big" | "small" | "new" | "old" | "good" | "bad" | "large" | "major" | "leading" | "global" | "international" | "local" | "national" | "first" | "second" | "third" | "high" | "low" | "strong" | "main" | "key" | "public" | "private" | "young" | "early" | "late" | "annual" | "digital" | "smart" | "modern" | "recent" | "former" | "current" | "next" | "last" | "best" | "top" | "full" | "real" | "free" | "open" | "own" | "other" | "same" | "different" | "important" | "successful" | "famous" | "popular" | "major" | "financial" | "industrial" | "technical" | "scientific" | "medical" | "legal" | "commercial" | "economic" | "political" | "social" | "cultural" | "natural") {
        return true;
    }
    w.len() > 4
        && (w.ends_with("ous") || w.ends_with("ful") || w.ends_with("ive") || w.ends_with("able") || w.ends_with("ible") || w.ends_with("al") || w.ends_with("ic") || w.ends_with("less") || w.ends_with("ish") || w.ends_with("ary"))
}

fn verb_tag(form: &str, lemma: &str) -> &'static str {
    if form.ends_with("ing") {
        "VBG"
    } else if form == lemma {
        "VB"
    } else if form.ends_with('s') && !form.ends_with("ss") {
        "VBZ"
    } else {
        "VBD"
    }
}

const EN_VERB_GROUPS: &[(&str, &[&str])] = &[
    ("found", &["found", "founds", "founded", "founding"]),
    ("co-found", &["co-found", "co-founds", "co-founded", "co-founding", "cofound", "cofounded"]),
    ("establish", &["establish", "establishes", "established", "establishing"]),
    ("create", &["create", "creates", "created", "creating"]),
    ("start", &["start", "starts", "started", "starting"]),
    ("work", &["work", "works", "worked", "working"]),
    ("employ", &["employ", "employs", "employed", "employing"]),
    ("hire", &["hire", "hires", "hired", "hiring"]),
    ("join", &["join", "joins", "joined", "joining"]),
    ("lead", &["lead", "leads", "led", "leading"]),
    ("manage", &["manage", "manages", "managed", "managing"]),
    ("head", &["head", "heads", "headed", "heading"]),
    ("run", &["run", "runs", "ran", "running"]),
    ("own", &["own", "owns", "owned", "owning"]),
    ("develop", &["develop", "develops", "developed", "developing"]),
    ("write", &["write", "writes", "wrote", "written", "writing"]),
    ("publish", &["publish", "publishes", "published", "publishing"]),
    ("invest", &["invest", "invests", "invested", "investing"]),
    ("partner", &["partner", "partners", "partnered", "partnering"]),
    ("collaborate", &["collaborate", "collaborates", "collaborated", "collaborating"]),
    ("merge", &["merge", "merges", "merged", "merging"]),
    ("base", &["base", "bases", "based", "basing"]),
    ("locate", &["locate", "locates", "located", "locating"]),
    ("situate", &["situate", "situates", "situated", "situating"]),
    ("headquarter", &["headquarter", "headquarters", "headquartered", "headquartering"]),
    ("bear", &["bear", "bears", "bore", "born", "borne", "bearing"]),
    ("acquire", &["acquire", "acquires", "acquired", "acquiring"]),
    ("buy", &["buy", "buys", "bought", "buying"]),
    ("set", &["set", "sets", "setting"]),
    ("launch", &["launch", "launches", "launched", "launching"]),
    ("use", &["use", "uses", "used", "using"]),
    ("provide", &["provide", "provides", "provided", "providing"]),
    ("include", &["include", "includes", "included", "including"]),
    ("become", &["become", "becomes", "became", "becoming"]),
    ("make", &["make", "makes", "made", "making"]),
    ("build", &["build", "builds", "built", "building"]),
    ("sell", &["sell", "sells", "sold", "selling"]),
    ("produce", &["produce", "produces", "produced", "producing"]),
    ("operate", &["operate", "operates", "operated", "operating"]),
    ("design", &["design", "designs", "designed", "designing"]),
    ("support", &["support", "supports", "supported", "supporting"]),
    ("announce", &["announce", "announces", "announced", "announcing"]),
    ("say", &["say", "says", "said", "saying"]),
    ("live", &["live", "lives", "lived", "living"]),
    ("study", &["study", "studies", "studied", "studying"]),
    ("teach", &["teach", "teaches", "taught", "teaching"]),
    ("win", &["win", "wins", "won", "winning"]),
    ("visit", &["visit", "visits", "visited", "visiting"]),
    ("release", &["release", "releases", "released", "releasing"]),
    // German
    ("gründen", &["gründen", "gründet", "gründete", "gegründet"]),
    ("errichten", &["errichten", "errichtet", "errichtete"]),
    ("arbeiten", &["arbeiten", "arbeitet", "arbeitete"]),
    ("beschäftigen", &["beschäftigen", "beschäftigt", "beschäftigte"]),
    ("anstellen", &["anstellen", "angestellt", "stellt an"]),
    ("befinden", &["befinden", "befindet", "befand"]),
    ("liegen", &["liegen", "liegt", "lag"]),
    ("sitzen", &["sitzen", "sitzt", "saß"]),
    ("gebären", &["gebären", "geboren", "geboren"]),
    ("erwerben", &["erwerben", "erwirbt", "erworben"]),
    ("kaufen", &["kaufen", "kauft", "gekauft"]),
    ("übernehmen", &["übernehmen", "übernimmt", "übernommen"]),
    // French
    ("fonder", &["fonder", "fonde", "fondé", "fondée", "fondent"]),
    ("créer", &["créer", "crée", "créé", "créée", "créent"]),
    ("établir", &["établir", "établi", "établit"]),
    ("travailler", &["travailler", "travaille", "travaillé"]),
    ("employer", &["employer", "employé", "emploie"]),
    ("embaucher", &["embaucher", "embauché"]),
    ("situer", &["situer", "situé", "située"]),
    ("baser", &["baser", "basé", "basée"]),
    ("implanter", &["implanter", "implanté"]),
    ("naître", &["naître", "né", "née"]),
    ("acquérir", &["acquérir", "acquiert", "acquis"]),
    ("racheter", &["racheter", "racheté"]),
    // Spanish / Portuguese
    ("fundar", &["fundar", "fundó", "fundado", "fundada"]),
    ("crear", &["crear", "creó", "creado", "creada"]),
    ("criar", &["criar", "crió", "criado"]),
    ("establecer", &["establecer", "estableció", "establecido"]),
    ("estabelecer", &["estabelecer", "estabeleceu", "estabelecido"]),
    ("trabajar", &["trabajar", "trabajó", "trabajado"]),
    ("trabalhar", &["trabalhar", "trabalhou", "trabalhado"]),
    ("emplear", &["emplear", "empleó", "empleado"]),
    ("empregar", &["empregar", "empregou", "empregado"]),
    ("contratar", &["contratar", "contrató", "contratado"]),
    ("ubicar", &["ubicar", "ubicó", "ubicado"]),
    ("situar", &["situar", "situó", "situado"]),
    ("localizar", &["localizar", "localizou", "localizado"]),
    ("sediar", &["sediar", "sediou", "sediado"]),
    ("tener", &["tener", "tiene", "tenido"]),
    ("nacer", &["nacer", "nació", "nacido"]),
    ("nascer", &["nascer", "nasceu", "nascido"]),
    ("adquirir", &["adquirir", "adquirió", "adquirido"]),
    ("comprar", &["comprar", "compró", "comprado"]),
];

pub fn en_verb_form(word: &str) -> Option<(&'static str, &'static str)> {
    static FORMS: LazyLock<HashMap<&'static str, (&'static str, &'static str)>> = LazyLock::new(|| {
        let mut map = HashMap::new();
        for (lemma, forms) in EN_VERB_GROUPS {
            for form in *forms {
                map.entry(*form).or_insert((verb_tag(form, lemma), *lemma));
            }
        }
        map
    });
    FORMS.get(word).copied()
}

// ── Chinese / Japanese lexicon ──────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub struct ZhWord {
    pub pos: &'static str,
    pub tag: &'static str,
    pub lemma: &'static str,
    pub entity: Option<&'static str>,
}

const ZH_LOCATIONS: &[&str] = &[
    "中国", "美国", "日本", "德国", "法国", "英国", "意大利", "西班牙", "俄罗斯", "印度",
    "加拿大", "澳大利亚", "韩国", "新加坡", "瑞士", "荷兰", "瑞典", "巴西", "墨西哥", "泰国",
    "越南", "马来西亚", "印度尼西亚", "菲律宾", "新西兰", "爱尔兰", "土耳其", "埃及", "南非",
    "北京", "上海", "广州", "深圳", "杭州", "南京", "成都", "武汉", "西安", "重庆", "天津",
    "苏州", "香港", "澳门", "台湾", "纽约", "伦敦", "巴黎", "东京", "柏林", "莫斯科", "硅谷",
    "浦东", "中关村", "长江", "黄河", "太平洋", "大西洋", "亚洲", "欧洲", "美洲", "非洲",
];

const ZH_ORGS: &[&str] = &[
    "阿里巴巴", "腾讯", "字节跳动", "百度", "华为", "小米", "京东", "美团", "拼多多", "网易",
    "新浪", "搜狐", "中国银行", "工商银行", "建设银行", "农业银行", "招商银行", "清华大学",
    "北京大学", "复旦大学", "浙江大学", "上海交通大学", "南京大学", "武汉大学", "中山大学",
    "微软", "苹果", "谷歌", "亚马逊", "特斯拉", "三星", "丰田", "索尼", "英特尔", "英伟达",
    "高通", "脸书", "推特", "滴滴", "蚂蚁集团", "蚂蚁金服", "中国移动", "中国联通", "中国电信",
    "国家电网", "中石油", "中石化", "海尔", "格力", "美的", "宁德时代", "比亚迪", "理想汽车",
    "蔚来", "小鹏汽车", "华为技术", "腾讯科技", "阿里巴巴集团", "中国",
];

const ZH_PRODUCTS: &[&str] = &[
    "微信", "支付宝", "淘宝", "天猫", "抖音", "快手", "微博", "钉钉", "飞书", "鸿蒙",
    "百度地图", "高德地图", "京东商城", "网易云音乐", "腾讯视频", "爱奇艺", "哔哩哔哩",
];

const ZH_KNOWN_PERSONS: &[&str] = &[
    "张三", "李四", "王五", "赵六", "马云", "马化腾", "任正非", "雷军", "刘强东", "李彦宏",
    "张一鸣", "王健林", "董明珠", "曹德旺", "钟睒睒", "黄峥", "丁磊", "周鸿祎", "罗永浩",
    "王传福", "曾毓群", "李书福", "杨元庆", "柳传志", "张瑞敏", "何享健", "许家印",
];

const ZH_LANGUAGES: &[&str] = &[
    "中文", "汉语", "英语", "英文", "日语", "法语", "德语", "西班牙语", "俄语", "阿拉伯语",
    "葡萄牙语", "韩语", "意大利语", "荷兰语", "瑞典语",
];

const ZH_NORP: &[&str] = &["美国人", "中国人", "日本人", "英国人", "法国人", "德国人", "欧洲人", "亚洲人", "非洲人"];

const ZH_ORG_SUFFIXES: &[&str] = &[
    "股份有限公司", "有限责任公司", "有限公司", "集团公司", "公司", "集团", "大学", "学院",
    "研究院", "研究所", "实验室", "银行", "医院", "政府", "委员会", "协会", "基金会",
    "出版社", "电视台", "通讯社", "事务所", "工作室", "科技", "网络", "控股", "企业",
    "工厂", "中心",
];

const ZH_TITLES: &[&str] = &[
    "首席执行官", "首席技术官", "首席财务官", "首席运营官", "总裁", "董事长", "创始人",
    "联合创始人", "总经理", "副总经理", "经理", "董事", "工程师", "员工", "副总裁",
    "主管", "负责人", "主席", "院长", "校长", "教授", "博士", "先生", "女士",
];

const ZH_VERB_GROUPS: &[(&str, &[&str])] = &[
    ("创立", &["创立", "创立了"]),
    ("创建", &["创建", "创建了"]),
    ("成立", &["成立", "成立了"]),
    ("创办", &["创办", "创办了"]),
    ("设立", &["设立", "设立了"]),
    ("任职", &["任职"]),
    ("就职", &["就职"]),
    ("工作", &["工作"]),
    ("位于", &["位于"]),
    ("坐落", &["坐落", "坐落于"]),
    ("总部设", &["总部设", "总部设在"]),
    ("设在", &["设在"]),
    ("出生", &["出生", "出生于"]),
    ("收购", &["收购", "收购了"]),
    ("并购", &["并购", "并购了"]),
    ("加入", &["加入", "加入了"]),
    ("领导", &["领导"]),
    ("管理", &["管理"]),
    ("拥有", &["拥有"]),
    ("开发", &["开发", "开发了"]),
    ("撰写", &["撰写"]),
    ("出版", &["出版"]),
    ("发表", &["发表"]),
    ("投资", &["投资"]),
    ("合作", &["合作"]),
    ("合并", &["合并"]),
    ("雇佣", &["雇佣"]),
    ("聘用", &["聘用"]),
    ("担任", &["担任"]),
    ("出任", &["出任"]),
    ("负责", &["负责"]),
    ("使用", &["使用"]),
    ("提供", &["提供"]),
    ("发布", &["发布"]),
    ("推出", &["推出"]),
    ("生产", &["生产"]),
    ("制造", &["制造"]),
    ("经营", &["经营"]),
    ("销售", &["销售"]),
    ("购买", &["购买"]),
    ("建立", &["建立"]),
    ("是", &["是"]),
    ("有", &["有"]),
    ("表示", &["表示"]),
    ("宣布", &["宣布"]),
    ("称", &["称"]),
    ("说", &["说"]),
    // Japanese lexical verbs (kanji forms shared with the CJK tokenizer)
    ("設立", &["設立"]),
    ("創立", &["創立"]),
    ("勤務", &["勤務"]),
    ("在籍", &["在籍"]),
    ("出生", &["出生"]),
    ("買収", &["買収"]),
];

const ZH_PREPS: &[&str] = &[
    "在", "于", "由", "被", "从", "到", "对", "向", "为", "把", "将", "以", "当", "按",
    "比", "给", "往", "离", "距", "自从", "通过", "关于", "对于", "根据", "按照", "随着",
    "によって", "について", "として", "から", "まで", "より", "で", "に", "を", "へ",
];

const ZH_CONJ: &[&str] = &["和", "与", "及", "以及", "或", "或者", "而", "但", "但是", "并且", "并", "且", "跟", "同", "と", "や"];
const ZH_PRONOUNS: &[&str] = &["我们", "他们", "她们", "它们", "我", "你", "他", "她", "它", "这", "那", "其", "该", "自己", "大家", "谁", "什么"];
const ZH_ADVERBS: &[&str] = &["已经", "曾经", "正在", "将", "将会", "目前", "现在", "今年", "去年", "明年", "也", "都", "很", "最", "更", "又", "还", "就", "才", "非常", "十分", "大约", "约", "共", "总共"];
const ZH_NEG: &[&str] = &["不", "没", "没有", "未", "并未", "从未", "未曾", "别", "无", "不会", "不能", "不是"];
const ZH_PARTICLES: &[&str] = &["了", "的", "地", "得", "着", "过", "吗", "呢", "吧", "啊", "等", "之", "所", "者", "所", "は", "が", "の"];
const ZH_COMMON_NOUNS: &[&str] = &[
    "总部", "一家", "一个", "这家", "那家", "一家公司", "股份", "股票", "业务", "市场", "产品",
    "服务", "技术", "数据", "系统", "平台", "用户", "项目", "行业", "产业", "经济", "金融",
    "资本", "企业", "团队", "员工", "创始人", "经理", "总裁", "董事", "工程师", "首席",
    "先生", "女士", "教授", "博士", "公司", "集团", "大学", "学院", "银行", "医院", "政府",
    "中心", "协会", "基金", "研究会", "实验室", "年", "月", "日", "时", "分", "秒",
    "百分之", "万", "亿", "元", "美元", "人民币", "欧元", "英镑", "日元",
];

/// Common Chinese words that start with a surname character and must not become
/// heuristic person names.
const ZH_COMMON_WORDS: &[&str] = &[
    "方法", "方面", "方向", "方式", "时间", "时候", "时期", "时代", "高度", "高级", "高效",
    "马上", "王国", "国内", "国家", "国际", "文化", "文明", "文章", "文字", "明白", "明确",
    "成功", "成为", "成本", "安全", "安排", "安装", "客户", "客厅", "产品", "产业", "市场",
    "公司", "集团", "技术", "科技", "数据", "系统", "平台", "用户", "项目", "服务", "团队",
    "管理", "运营", "投资", "融资", "合作", "发展", "建设", "改革", "开放", "创新", "创业",
    "企业", "行业", "经济", "金融", "资本", "股东", "董事", "经理", "总裁", "员工", "负责",
    "工程", "程序", "方案", "计划", "目标", "问题", "内容", "情况", "结果", "原因", "条件",
    "环境", "资源", "能力", "经验", "水平", "质量", "数量", "规模", "速度", "效率", "价值",
    "价格", "费用", "收入", "利润", "风险", "机会", "挑战", "战略", "政策", "法律", "法规",
    "制度", "规则", "标准", "流程", "步骤", "阶段", "过程", "范围", "领域", "地区", "地方",
    "城市", "农村", "社会", "政府", "人民", "群众", "组织", "机构", "部门", "单位", "学校",
    "学生", "老师", "教师", "教授", "医生", "医院", "银行", "基金", "保险", "证券", "交易",
    "合同", "协议", "文件", "报告", "消息", "新闻", "媒体", "网络", "网站", "软件", "硬件",
    "设备", "机器", "汽车", "手机", "电脑", "芯片", "电池", "能源", "电力", "石油", "化工",
    "医药", "生物", "农业", "工业", "商业", "贸易", "物流", "旅游", "餐饮", "娱乐", "游戏",
    "音乐", "电影", "电视", "广告", "品牌", "销售", "采购", "生产", "制造", "研发", "设计",
    "测试", "维护", "支持", "咨询", "培训", "教育", "研究", "分析", "调查", "统计", "计算",
    "算法", "模型", "智能", "自动", "数字", "信息", "安全", "隐私", "权限", "账户", "密码",
    "王", "李", "张", "刘", "陈", "杨", "黄", "赵", "周", "吴", "徐", "孙", "马", "朱",
    "胡", "郭", "何", "高", "林", "罗", "郑", "梁", "谢", "宋", "唐", "许", "邓", "冯",
];

/// Common Chinese surnames (百家姓 common subset).
const ZH_SURNAMES: &str = "赵钱孙李周吴郑王冯陈褚卫蒋沈韩杨朱秦尤许何吕施张孔曹严华金魏陶姜戚谢邹喻柏水窦章云苏潘葛奚范彭郎鲁韦昌马苗凤花方俞任袁柳酆鲍史唐费廉岑薛雷贺倪汤滕殷罗毕郝邬安常乐于时傅皮卞齐康伍余元卜顾孟平黄和穆萧尹姚邵湛汪祁毛禹狄米贝明臧计伏成戴谈宋茅庞熊纪舒屈项祝董梁杜阮蓝闵席季麻强贾路娄危江童颜郭梅盛林刁钟徐邱骆高夏蔡田樊胡凌霍虞万支柯昝管卢莫经房裘缪干解应宗丁宣邓郁单杭洪包诸左石崔吉钮龚程嵇邢滑裴陆荣翁荀羊於惠甄曲家封芮羿储靳汲邴糜松井段富巫乌焦巴弓牧隗山谷车侯宓蓬全郗班仰秋仲伊宫宁仇栾暴甘钭厉戎祖武符刘景詹束龙叶幸司韶郜黎蓟薄印宿白怀蒲邰从鄂索咸籍赖卓蔺屠蒙池乔阴胥能苍双闻莘党翟谭贡劳逄姬申扶堵冉宰郦雍桑桂濮牛寿通边扈燕冀郏浦尚农温别庄晏柴瞿阎充慕连茹习宦艾鱼容向古易慎戈廖庾终暨居衡步都耿满弘匡国文寇广禄阙东欧殳沃利蔚越夔隆师巩厍聂晁勾敖融冷訾辛阚那简饶空曾毋沙乜养鞠须丰巢关蒯相查后荆红游竺权逯盖益桓公";

const ZH_COMPOUND_SURNAMES: &[&str] = &[
    "欧阳", "司马", "上官", "诸葛", "东方", "皇甫", "尉迟", "公孙", "慕容", "令狐", "宇文",
    "长孙", "司徒", "司空", "夏侯", "轩辕", "端木", "百里", "东郭", "西门", "南宫", "独孤",
    "呼延", "羊舌", "微生", "梁丘", "左丘", "公羊", "公冶", "宗政", "濮阳", "淳于", "单于",
    "太叔", "申屠", "仲孙", "钟离", "鲜于", "闾丘", "乐正", "公良", "拓跋", "夹谷", "宰父",
    "谷梁", "段干", "南门", "第五", "东门",
];

const ZH_BAD_NAME_CHARS: &str = "的了在于是和与及为对从到将把向并而但也都很最更这那个我你他她它们有没不未已曾将会能可要就于以之其所等以及，。；：、！？（）()《》 \t\n";

fn build_zh_words() -> HashMap<&'static str, ZhWord> {
    let mut map: HashMap<&'static str, ZhWord> = HashMap::new();
    let mut insert = |word: &'static str, pos: &'static str, tag: &'static str, lemma: &'static str, entity: Option<&'static str>| {
        map.entry(word).or_insert(ZhWord { pos, tag, lemma, entity });
    };
    for w in ZH_LOCATIONS { insert(w, "PROPN", "NNP", w, Some("GPE")); }
    for w in ZH_ORGS { insert(w, "PROPN", "NNP", w, Some("ORG")); }
    for w in ZH_PRODUCTS { insert(w, "PROPN", "NNP", w, Some("PRODUCT")); }
    for w in ZH_KNOWN_PERSONS { insert(w, "PROPN", "NNP", w, Some("PERSON")); }
    for w in ZH_LANGUAGES { insert(w, "PROPN", "NNP", w, Some("LANGUAGE")); }
    for w in ZH_NORP { insert(w, "PROPN", "NNP", w, Some("NORP")); }
    for w in ZH_TITLES { insert(w, "NOUN", "NN", w, None); }
    for w in ZH_ORG_SUFFIXES { insert(w, "NOUN", "NN", w, None); }
    for w in ZH_COMMON_NOUNS { insert(w, "NOUN", "NN", w, None); }
    for (lemma, forms) in ZH_VERB_GROUPS {
        for form in *forms { insert(form, "VERB", "VV", lemma, None); }
    }
    for w in ZH_PREPS { insert(w, "ADP", "IN", w, None); }
    for w in ZH_CONJ { insert(w, "CCONJ", "CC", w, None); }
    for w in ZH_PRONOUNS { insert(w, "PRON", "PRP", w, None); }
    for w in ZH_ADVERBS { insert(w, "ADV", "RB", w, None); }
    for w in ZH_NEG { insert(w, "PART", "RB", w, None); }
    for w in ZH_PARTICLES { insert(w, "PART", "RP", w, None); }
    map
}

pub fn zh_words() -> &'static HashMap<&'static str, ZhWord> {
    static WORDS: LazyLock<HashMap<&'static str, ZhWord>> = LazyLock::new(build_zh_words);
    &WORDS
}

pub fn zh_word(w: &str) -> Option<ZhWord> { zh_words().get(w).copied() }

pub fn zh_max_word_chars() -> usize {
    static MAX: LazyLock<usize> = LazyLock::new(|| zh_words().keys().map(|k| k.chars().count()).max().unwrap_or(1));
    *MAX
}

/// Longest known org suffix at the end of a token/text.
pub fn zh_org_suffix_of(text: &str) -> Option<&'static str> {
    let mut best: Option<&'static str> = None;
    for suffix in ZH_ORG_SUFFIXES {
        if text.ends_with(suffix) && best.map(|b| suffix.chars().count() > b.chars().count()).unwrap_or(true) {
            best = Some(*suffix);
        }
    }
    best
}

pub fn zh_is_surname_char(c: char) -> bool { ZH_SURNAMES.contains(c) }
pub fn zh_is_compound_surname(s: &str) -> bool { ZH_COMPOUND_SURNAMES.contains(&s) }
pub fn zh_is_bad_name_char(c: char) -> bool { ZH_BAD_NAME_CHARS.contains(c) }

pub fn zh_stop_word(w: &str) -> bool {
    matches!(w, "的" | "了" | "是" | "在" | "于" | "由" | "被" | "和" | "与" | "及" | "为" | "对" | "从" | "到" | "将" | "把" | "向" | "并" | "而" | "但" | "也" | "都" | "很" | "最" | "更" | "这" | "那" | "其" | "该" | "一个" | "一家" | "这家" | "那家" | "目前" | "现在" | "已经" | "曾经" | "宣布" | "表示" | "称" | "说" | "总部" | "公司" | "集团" | "年" | "月" | "日" | "万" | "亿" | "元" | "美元" | "人民币")
}

pub fn zh_common_word(w: &str) -> bool {
    ZH_COMMON_WORDS.contains(&w) || zh_words().contains_key(w)
}

pub fn zh_title_word(w: &str) -> bool { ZH_TITLES.contains(&w) }
pub fn zh_is_org_suffix_word(w: &str) -> bool { ZH_ORG_SUFFIXES.contains(&w) }
pub fn zh_is_location(w: &str) -> bool { ZH_LOCATIONS.contains(&w) }
pub fn zh_is_known_org(w: &str) -> bool { ZH_ORGS.contains(&w) }

// ── Relation extraction tables (upstream dep_relation_extractor.py) ──

const VERB_RELATIONS: &[(&str, &str)] = &[
    ("found+by", "founded_by"), ("co-found+by", "founded_by"), ("establish+by", "founded_by"),
    ("create+by", "founded_by"), ("set+up", "founded_by"), ("start+by", "founded_by"),
    ("work+for", "works_for"), ("employ+by", "works_for"), ("hire+by", "works_for"), ("join", "works_for"),
    ("lead+by", "works_for"), ("manage+by", "works_for"), ("head+by", "works_for"), ("run+by", "works_for"),
    ("own+by", "owns"), ("develop+by", "develops"), ("write+by", "wrote"), ("publish+by", "published"),
    ("invest+in", "invests_in"), ("partner+with", "partners_with"), ("collaborate+with", "collaborates_with"),
    ("merge+with", "merged_with"), ("subsidiar+y", "is_subsidiary_of"), ("base+in", "located_in"),
    ("locate+in", "located_in"), ("situate+in", "located_in"), ("headquarter+in", "located_in"),
    ("bear+in", "born_in"), ("bear+on", "born_in"), ("acquire+by", "acquired"), ("buy+by", "acquired"),
    // German
    ("gründen+von", "founded_by"), ("errichten+von", "founded_by"), ("arbeiten+für", "works_for"),
    ("beschäftigen+bei", "works_for"), ("anstellen+bei", "works_for"), ("sich+befinden", "located_in"),
    ("liegen+in", "located_in"), ("sitzen+in", "located_in"), ("gebären+in", "born_in"),
    ("gebären+am", "born_in"), ("erwerben+durch", "acquired"), ("kaufen+durch", "acquired"),
    ("übernehmen+durch", "acquired"),
    // French
    ("fonder+par", "founded_by"), ("créer+par", "founded_by"), ("établir+par", "founded_by"),
    ("travailler+pour", "works_for"), ("employer+par", "works_for"), ("embaucher+par", "works_for"),
    ("situer+à", "located_in"), ("baser+à", "located_in"), ("implanter+à", "located_in"),
    ("naître+à", "born_in"), ("acquérir+par", "acquired"), ("racheter+par", "acquired"),
    // Spanish + Portuguese
    ("fundar+por", "founded_by"), ("crear+por", "founded_by"), ("criar+por", "founded_by"),
    ("establecer+por", "founded_by"), ("estabelecer+por", "founded_by"), ("trabajar+para", "works_for"),
    ("trabalhar+para", "works_for"), ("emplear+por", "works_for"), ("empregar+por", "works_for"),
    ("contratar+por", "works_for"), ("ubicar+en", "located_in"), ("situar+en", "located_in"),
    ("localizar+em", "located_in"), ("situar+em", "located_in"), ("sediar+em", "located_in"),
    ("tener+sede", "located_in"), ("nacer+en", "born_in"), ("nascer+em", "born_in"),
    ("adquirir+por", "acquired"), ("comprar+por", "acquired"),
    // Chinese
    ("创立+由", "founded_by"), ("创建+由", "founded_by"), ("成立+由", "founded_by"),
    ("创办+由", "founded_by"), ("设立+由", "founded_by"), ("任职+于", "works_for"),
    ("就职+于", "works_for"), ("工作+在", "works_for"), ("位于+在", "located_in"),
    ("坐落+在", "located_in"), ("总部设+在", "located_in"), ("出生+在", "born_in"),
    ("出生+于", "born_in"), ("收购+由", "acquired"), ("并购+由", "acquired"),
    // Japanese
    ("設立+によって", "founded_by"), ("創立+によって", "founded_by"), ("勤務+で", "works_for"),
    ("在籍+で", "works_for"), ("位置+に", "located_in"), ("所在+に", "located_in"),
    ("本社+を", "located_in"), ("出生+に", "born_in"), ("買収+によって", "acquired"),
];

/// Active-voice direct-verb rules added on top of the upstream passive/prep tables.
/// `(lemma, predicate, reverse)` — reverse swaps subject/object (e.g. "Jobs founded
/// Apple" -> founded_by(Apple, Jobs)).
const ACTIVE_VERB_RELATIONS: &[(&str, &str, bool)] = &[
    ("found", "founded_by", true), ("co-found", "founded_by", true),
    ("establish", "founded_by", true), ("create", "founded_by", true), ("start", "founded_by", true),
    ("acquire", "acquired", true), ("buy", "acquired", true),
    ("employ", "works_for", true), ("hire", "works_for", true),
    ("develop", "develops", false), ("write", "wrote", false), ("publish", "published", false),
    ("own", "owns", false), ("lead", "works_for", false), ("manage", "works_for", false),
    ("head", "works_for", false), ("run", "works_for", false), ("work", "works_for", false),
    ("join", "works_for", false), ("base", "located_in", false), ("locate", "located_in", false),
    ("situate", "located_in", false), ("headquarter", "located_in", false), ("bear", "born_in", false),
    // Chinese
    ("创立", "founded_by", true), ("创建", "founded_by", true), ("成立", "founded_by", true),
    ("创办", "founded_by", true), ("设立", "founded_by", true), ("收购", "acquired", true),
    ("并购", "acquired", true), ("位于", "located_in", false), ("坐落", "located_in", false),
    ("总部设", "located_in", false), ("设在", "located_in", false), ("出生", "born_in", false),
    ("任职", "works_for", false), ("就职", "works_for", false), ("工作", "works_for", false),
    ("加入", "works_for", false), ("领导", "works_for", false), ("管理", "works_for", false),
    ("拥有", "owns", false), ("开发", "develops", false), ("出版", "published", false),
    ("发表", "published", false), ("撰写", "wrote", false), ("投资", "invests_in", false),
    ("合作", "collaborates_with", false), ("合并", "merged_with", false),
    ("雇佣", "works_for", true), ("聘用", "works_for", true),
    // German / French / Spanish / Portuguese / Japanese active forms
    ("gründen", "founded_by", true), ("errichten", "founded_by", true), ("arbeiten", "works_for", false),
    ("liegen", "located_in", false), ("sitzen", "located_in", false), ("gebären", "born_in", false),
    ("erwerben", "acquired", true), ("kaufen", "acquired", true), ("übernehmen", "acquired", true),
    ("fonder", "founded_by", true), ("créer", "founded_by", true), ("établir", "founded_by", true),
    ("travailler", "works_for", false), ("situer", "located_in", false), ("baser", "located_in", false),
    ("implanter", "located_in", false), ("naître", "born_in", false), ("acquérir", "acquired", true),
    ("racheter", "acquired", true),
    ("fundar", "founded_by", true), ("crear", "founded_by", true), ("criar", "founded_by", true),
    ("establecer", "founded_by", true), ("estabelecer", "founded_by", true), ("trabajar", "works_for", false),
    ("trabalhar", "works_for", false), ("ubicar", "located_in", false), ("localizar", "located_in", false),
    ("sediar", "located_in", false), ("nacer", "born_in", false), ("nascer", "born_in", false),
    ("adquirir", "acquired", true), ("comprar", "acquired", true),
    ("設立", "founded_by", true), ("創立", "founded_by", true), ("在籍", "works_for", false),
    ("出生", "born_in", false), ("買収", "acquired", true),
];

pub fn verb_relation(verb: &str, prep: Option<&str>) -> Option<&'static str> {
    match prep {
        Some(p) => {
            let key = format!("{verb}+{p}");
            VERB_RELATIONS.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        }
        None => VERB_RELATIONS.iter().find(|(k, _)| *k == verb).map(|(_, v)| *v),
    }
}

pub fn active_verb_relation(verb: &str) -> Option<(&'static str, bool)> {
    ACTIVE_VERB_RELATIONS
        .iter()
        .find(|(k, _, _)| *k == verb)
        .map(|(_, p, r)| (*p, *r))
}

pub fn multi_hop(rel: &str, rel2: &str) -> Option<&'static str> {
    match (rel, rel2) {
        ("ceo_of", "is_subsidiary_of") => Some("works_for"),
        ("ceo_of", "located_in") => Some("works_for"),
        ("works_for", "is_subsidiary_of") => Some("works_for"),
        ("founded_by", "is_subsidiary_of") => Some("founded_by"),
        _ => None,
    }
}

/// `_COPULA_TITLE_MAP` (English upstream + Chinese titles).
const COPULA_TITLE_MAP: &[(&str, &[&str])] = &[
    ("ceo", &["ceo_of", "works_for"]),
    ("cto", &["works_for"]),
    ("cfo", &["works_for"]),
    ("coo", &["works_for"]),
    ("vp", &["works_for"]),
    ("director", &["works_for"]),
    ("manager", &["works_for"]),
    ("engineer", &["works_for"]),
    ("employee", &["works_for"]),
    ("founder", &["founded_by"]),
    ("co-founder", &["founded_by"]),
    ("president", &["works_for"]),
    ("chairman", &["works_for"]),
    ("首席执行官", &["ceo_of", "works_for"]),
    ("首席技术官", &["works_for"]),
    ("首席财务官", &["works_for"]),
    ("首席运营官", &["works_for"]),
    ("总裁", &["ceo_of", "works_for"]),
    ("董事长", &["works_for"]),
    ("创始人", &["founded_by"]),
    ("联合创始人", &["founded_by"]),
    ("经理", &["works_for"]),
    ("总经理", &["works_for"]),
    ("董事", &["works_for"]),
    ("工程师", &["works_for"]),
    ("员工", &["works_for"]),
    ("副总裁", &["works_for"]),
    ("负责人", &["works_for"]),
];

pub fn copula_title_relations(title: &str) -> Option<&'static [&'static str]> {
    let lower = title.to_lowercase();
    for (keyword, rels) in COPULA_TITLE_MAP {
        if lower.contains(keyword) {
            return Some(rels);
        }
    }
    None
}

/// Passive agent markers per language; the candidate list is what upstream
/// `_extract_from_root` scans when looking up a passive verb relation.
pub fn is_agent_marker(text: &str, language: &str) -> bool {
    let t = text.to_lowercase();
    match language {
        "zh" => t == "由" || t == "被",
        "ja" => t == "によって" || t == "に" || t == "を",
        "de" => t == "von" || t == "durch",
        "fr" => t == "par",
        "es" | "pt" => t == "por",
        _ => t == "by",
    }
}

pub fn passive_prep_candidates() -> &'static [&'static str] {
    &["by", "von", "par", "por", "durch", "由", "によって"]
}

pub fn is_be_lemma(lemma: &str, language: &str) -> bool {
    let l = lemma.to_lowercase();
    match language {
        "zh" => l == "是",
        "ja" => l == "だ" || l == "です" || l == "である",
        "de" => matches!(l.as_str(), "sein" | "ist" | "war" | "waren" | "wurde" | "wurden" | "werden"),
        "fr" => matches!(l.as_str(), "être" | "est" | "était" | "sont" | "été"),
        "es" => matches!(l.as_str(), "ser" | "estar" | "es" | "fue" | "era"),
        "pt" => matches!(l.as_str(), "ser" | "estar" | "foi" | "era"),
        _ => matches!(l.as_str(), "be"),
    }
}

pub fn is_negation_token(text: &str) -> bool {
    matches!(text, "not" | "n't" | "never" | "no" | "不" | "没" | "没有" | "未" | "并未" | "从未" | "未曾" | "别" | "无" | "不会" | "不能" | "不是")
}

pub fn is_coordination_gap(gap: &str) -> bool {
    let trimmed = gap.trim().trim_matches(|c: char| matches!(c, ',' | '，' | '、' | ';' | '；')).trim();
    if trimmed.is_empty() {
        return gap.contains(',') || gap.contains('，') || gap.contains('、');
    }
    let lower = trimmed.to_lowercase();
    matches!(lower.as_str(), "and" | "or" | "&" | "和" | "与" | "及" | "以及" | "或" | "或者" | "跟" | "同" | ", and" | ", or" | ", 和" | ", 与" | ", 及")
        || lower.starts_with("and ")
        || lower.starts_with("or ")
        || lower.starts_with("和")
        || lower.starts_with("与")
        || lower.starts_with("及")
        || lower.starts_with("以及")
        || lower.starts_with("或")
}

// ── English NER dictionaries ────────────────────────────────────

pub const EN_PERSONS: &[&str] = &[
    "Steve Jobs", "Bill Gates", "Tim Cook", "Satya Nadella", "Elon Musk", "Mark Zuckerberg",
    "Jeff Bezos", "Sundar Pichai", "Sam Altman", "Jensen Huang", "Warren Buffett", "Barack Obama",
    "Joe Biden", "Donald Trump", "Xi Jinping", "Larry Page", "Sergey Brin", "Michael Dell",
    "Andy Jassy", "Susan Wojcicki", "Reed Hastings",
];

pub const EN_ORGS: &[&str] = &[
    "Apple", "Google", "Alphabet", "Microsoft", "Amazon", "Meta", "Facebook", "Tesla", "IBM",
    "Intel", "Nvidia", "Samsung", "Sony", "Toyota", "Alibaba", "Tencent", "ByteDance", "Baidu",
    "Huawei", "Xiaomi", "OpenAI", "Anthropic", "DeepSeek", "Twitter", "Uber", "Airbnb", "Netflix",
    "Spotify", "Adobe", "Oracle", "Salesforce", "SAP", "Siemens", "Bosch", "Volkswagen", "BMW",
    "Honda", "Ford", "Walmart", "Coca-Cola", "PepsiCo", "McDonald's", "Nike", "Starbucks", "Disney",
    "CNN", "BBC", "Reuters", "Bloomberg", "NASA", "WHO", "UN", "World Bank", "IMF",
    "European Union", "Red Cross", "MIT", "Harvard University", "Stanford University",
    "Oxford University", "Cambridge University", "Peking University", "Tsinghua University",
    "RAGFlow", "RayRAG", "Oracle", "Dell", "HP", "Cisco", "Zoom", "Slack", "LinkedIn",
];

pub const EN_GPE: &[&str] = &[
    "China", "Japan", "USA", "US", "United States", "United Kingdom", "UK", "Germany", "France",
    "Canada", "Australia", "India", "Russia", "Brazil", "Italy", "Spain", "South Korea",
    "North Korea", "Singapore", "Switzerland", "Netherlands", "Sweden", "Norway", "Denmark",
    "Finland", "Belgium", "Austria", "Poland", "Portugal", "Greece", "Turkey", "Mexico",
    "Argentina", "Chile", "Egypt", "South Africa", "Israel", "Iran", "Iraq", "Saudi Arabia",
    "UAE", "Thailand", "Vietnam", "Malaysia", "Indonesia", "Philippines", "New Zealand", "Ireland",
    "Scotland", "England", "Wales", "Taiwan", "Hong Kong", "Macau", "Beijing", "Shanghai",
    "Tokyo", "London", "Paris", "New York", "San Francisco", "Los Angeles", "Chicago", "Boston",
    "Seattle", "Washington", "Berlin", "Munich", "Sydney", "Melbourne", "Toronto", "Vancouver",
    "Moscow", "Delhi", "Mumbai", "Dubai", "Rome", "Madrid", "Barcelona", "Amsterdam", "Brussels",
    "Vienna", "Zurich", "Geneva", "Seoul", "Bangkok", "Shenzhen", "Hangzhou", "Guangzhou",
    "Chengdu", "Nanjing", "Wuhan", "Xi'an", "Suzhou", "Mountain View", "Palo Alto", "Silicon Valley",
    "New Delhi", "Sao Paulo", "California", "Texas", "New Jersey", "Washington, D.C.",
];

pub const EN_LOC: &[&str] = &[
    "Pacific", "Atlantic", "Indian Ocean", "Arctic", "Mediterranean", "Himalayas", "Amazon River",
    "Nile", "Yangtze", "Great Lakes", "Sahara", "Alps", "Rocky Mountains", "Mount Everest",
    "Lake Victoria", "Yellow River", "Yellow Sea", "South China Sea",
];

pub const EN_FAC: &[&str] = &[
    "Golden Gate Bridge", "Empire State Building", "Eiffel Tower", "White House", "Pentagon",
    "Kennedy Airport", "Heathrow Airport", "Beijing Capital Airport", "Grand Canal",
];

pub const EN_PRODUCTS: &[&str] = &[
    "Rust", "Python", "JavaScript", "TypeScript", "Kotlin", "Swift", "Scala", "Ruby", "PHP",
    "Haskell", "Elixir", "Erlang", "MATLAB", "React", "Vue", "Angular", "Svelte", "Django",
    "Flask", "FastAPI", "Spring", "Kubernetes", "Docker", "Linux", "Windows", "macOS", "Android",
    "iOS", "PostgreSQL", "MySQL", "SQLite", "MongoDB", "Redis", "Kafka", "RabbitMQ",
    "Elasticsearch", "OpenSearch", "TensorFlow", "PyTorch", "JAX", "Hugging Face", "BERT", "GPT-4",
    "ChatGPT", "Claude", "Gemini", "Llama", "GitHub", "GitLab", "AWS", "Azure", "Terraform",
    "Ansible", "Jenkins", "Prometheus", "Grafana", "Nginx", "Apache", "Spark", "Hadoop", "Flink",
    "ZVec", "Qdrant", "Milvus", "Ollama", "vLLM", "PySpark", "C++", "C#", "Node.js", "Go", "Java",
    "iPhone", "iPad", "MacBook", "Chrome", "Google Search", "Windows 11", "PlayStation", "Xbox",
];

pub const EN_LANGUAGES: &[&str] = &[
    "English", "Chinese", "French", "German", "Spanish", "Japanese", "Korean", "Russian", "Arabic",
    "Hindi", "Portuguese", "Italian", "Dutch", "Swedish", "Latin", "Greek", "Hebrew", "Thai",
    "Vietnamese",
];

pub const EN_NORP: &[&str] = &[
    "American", "British", "Indian", "Canadian", "Australian", "European", "Asian", "African",
    "Middle Eastern", "Latin American",
];

pub const EN_EVENTS: &[&str] = &[
    "World War I", "World War II", "World War 1", "World War 2", "Cold War", "COVID-19",
    "Olympic Games", "Olympics", "FIFA World Cup", "World Cup",
];

pub fn en_stop_capitalized(w: &str) -> bool {
    matches!(w, "The" | "A" | "An" | "This" | "That" | "These" | "Those" | "It" | "He" | "She" | "They" | "We" | "I" | "You" | "In" | "On" | "At" | "By" | "For" | "From" | "To" | "Of" | "With" | "As" | "But" | "And" | "Or" | "So" | "Yet" | "If" | "When" | "While" | "After" | "Before" | "Since" | "Until" | "During" | "However" | "Therefore" | "Thus" | "Also" | "Many" | "Some" | "Most" | "All" | "Each" | "Every" | "Both" | "No" | "Not" | "When" | "Where" | "Why" | "How" | "What" | "Who" | "Whose" | "Which" | "There" | "Here" | "Now" | "Then" | "Today" | "Yesterday" | "Tomorrow" | "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday" | "Sunday" | "January" | "February" | "March" | "April" | "May" | "June" | "July" | "August" | "September" | "October" | "November" | "December")
}

pub fn en_org_suffix_word(w: &str) -> bool {
    matches!(w.to_lowercase().as_str(), "inc" | "inc." | "incorporated" | "corp" | "corp." | "corporation" | "ltd" | "ltd." | "limited" | "llc" | "co" | "co." | "company" | "group" | "holdings" | "holding" | "technologies" | "technology" | "systems" | "labs" | "laboratories" | "university" | "institute" | "bank" | "foundation" | "agency" | "ministry" | "association" | "organization" | "partners" | "solutions" | "networks" | "software" | "airlines" | "motors" | "electronics" | "energy" | "pharmaceuticals" | "media" | "capital" | "ventures" | "trust" | "society" | "committee" | "council" | "federation" | "alliance" | "authority" | "office" | "bureau" | "department" | "college" | "school" | "hospital" | "press" | "news" | "times" | "post" | "journal")
}

pub fn en_stop_acronym(w: &str) -> bool {
    matches!(w, "AI" | "ML" | "LLM" | "API" | "HTTP" | "HTTPS" | "SQL" | "JSON" | "XML" | "HTML" | "CSS" | "CPU" | "GPU" | "RAM" | "ROM" | "USB" | "URL" | "PDF" | "CEO" | "CTO" | "CFO" | "COO" | "VP" | "HR" | "PR" | "IT" | "TV" | "AM" | "PM" | "OK" | "NO" | "NOT" | "AND" | "OR" | "THE" | "IN" | "ON" | "AT" | "TO" | "OF" | "IS" | "ARE" | "WAS" | "BE" | "DO" | "US" | "UK" | "EU" | "UN" | "ID" | "IP" | "OS" | "UI" | "UX" | "DB" | "IO" | "SDK" | "CLI" | "RPC" | "GRPC" | "TCP" | "UDP" | "DNS" | "TLS" | "SSL" | "JWT" | "YAML" | "CSV" | "PNG" | "JPG" | "MP4")
}

pub fn en_org_suffixes_pattern() -> &'static str {
    "Inc\\.?|Incorporated|Corp\\.?|Corporation|Ltd\\.?|Limited|LLC|L\\.L\\.C\\.|Co\\.?|Company|Group|Holdings?|Technologies|Technology|Systems|Labs?|Laboratories|University|Institute|Bank|Foundation|Agency|Ministry|Association|Organization|Partners|Solutions|Networks|Software|Airlines|Motors|Electronics|Energy|Pharmaceuticals|Media|Capital|Ventures|Trust|Society|Committee|Council|Federation|Alliance|Authority|Office|Bureau|Department|College|School|Hospital|Press|News|Times|Post|Journal"
}

// ── Regex spec collections ──────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateFilter { None, AcronymOrg, PersonCapitalized, WorkTitle }

pub struct RegexSpec {
    pub re: Regex,
    pub label: &'static str,
    pub priority: u8,
    pub filter: CandidateFilter,
}

pub struct DictSpec {
    pub re: Regex,
    pub label: &'static str,
    pub priority: u8,
}

fn dict_regex(words: &[&'static str]) -> Regex {
    let mut sorted: Vec<&str> = words.to_vec();
    sorted.sort_by_key(|w| std::cmp::Reverse(w.chars().count()));
    let alts: Vec<String> = sorted.iter().map(|w| regex::escape(w)).collect();
    let pattern = format!("\\b(?:{})\\b", alts.join("|"));
    Regex::new(&pattern).expect("valid dictionary regex")
}

pub fn en_dict_specs() -> &'static Vec<DictSpec> {
    static SPECS: LazyLock<Vec<DictSpec>> = LazyLock::new(|| {
        vec![
            DictSpec { re: dict_regex(EN_PERSONS), label: "PERSON", priority: 100 },
            DictSpec { re: dict_regex(EN_ORGS), label: "ORG", priority: 100 },
            DictSpec { re: dict_regex(EN_GPE), label: "GPE", priority: 100 },
            DictSpec { re: dict_regex(EN_LOC), label: "LOC", priority: 100 },
            DictSpec { re: dict_regex(EN_FAC), label: "FAC", priority: 100 },
            DictSpec { re: dict_regex(EN_PRODUCTS), label: "PRODUCT", priority: 100 },
            DictSpec { re: dict_regex(EN_LANGUAGES), label: "LANGUAGE", priority: 100 },
            DictSpec { re: dict_regex(EN_NORP), label: "NORP", priority: 100 },
            DictSpec { re: dict_regex(EN_EVENTS), label: "EVENT", priority: 100 },
        ]
    });
    &SPECS
}

pub fn regex_specs() -> &'static Vec<RegexSpec> {
    static SPECS: LazyLock<Vec<RegexSpec>> = LazyLock::new(|| {
        let mut specs = Vec::new();
        let mut add = |pattern: &str, label: &'static str, priority: u8, filter: CandidateFilter| {
            match Regex::new(pattern) {
                Ok(re) => specs.push(RegexSpec { re, label, priority, filter }),
                Err(error) => tracing::error!(%error, pattern, "GraphRAG local NER: invalid pattern skipped"),
            }
        };
        // English structural patterns
        let org_suffixes = en_org_suffixes_pattern();
        add(&format!("\\b(?:[A-Z][A-Za-z&.'\\-]*\\s+){{1,5}}(?:{org_suffixes})\\b\\.?"), "ORG", 95, CandidateFilter::None);
        add(r"\b(?:University|Institute|Bank|Ministry|Department|Agency|Organization|Company|Group|Corporation)\s+of\s+(?:[A-Z][A-Za-z&.'-]*)(?:\s+[A-Z][A-Za-z&.'-]*){0,4}\b", "ORG", 94, CandidateFilter::None);
        add(r"\b[A-Z]{2,6}\b", "ORG", 80, CandidateFilter::AcronymOrg);
        add(r"\b(?:Dr|Mr|Mrs|Ms|Prof|Sir)\.?\s+[A-Z][a-z]+(?:\s+[A-Z][a-z]+){0,2}\b", "PERSON", 96, CandidateFilter::None);
        add(r"\b[A-Z][a-z]+(?:\s+[A-Z][a-z]+){1,2}\b", "PERSON", 60, CandidateFilter::PersonCapitalized);
        add(r"\b(?:Mount|Mt\.|Lake|River|Sea|Ocean|Desert|Valley|Island|Islands|Mountain|Mountains|Bay|Gulf|Strait|Peninsula|Forest|Park)\s+[A-Z][A-Za-z]*(?:\s+[A-Z][A-Za-z]*)*\b", "LOC", 93, CandidateFilter::None);
        add(r"\b[A-Z][A-Za-z]*(?:\s+[A-Z][A-Za-z]*)*\s+(?:River|Lake|Mountains?|Sea|Ocean|Island|Islands|Valley|Desert|Bay|Gulf|Strait|Peninsula)\b", "LOC", 93, CandidateFilter::None);
        add(r"\b[A-Z][a-z]+(?:\s+[A-Z][a-z]+)*\s+(?:Conference|Summit|Festival|Awards?|Games|Cup|Expo|Forum|Symposium|Olympics)\b", "EVENT", 75, CandidateFilter::None);
        add(r"\b[A-Z][A-Za-z]+(?:\s+[A-Z][A-Za-z]+)*\s+(?:Act|Law|Amendment|Treaty|Convention|Regulation)\b", "LAW", 75, CandidateFilter::None);
        // dates / times / money / quantities
        add(r"\b\d{4}[-/]\d{1,2}[-/]\d{1,2}\b", "DATE", 90, CandidateFilter::None);
        add(r"\b(?:January|February|March|April|May|June|July|August|September|October|November|December)\s+\d{1,2}(?:st|nd|rd|th)?,?\s+\d{4}\b", "DATE", 90, CandidateFilter::None);
        add(r"\b\d{1,2}(?:st|nd|rd|th)?\s+(?:January|February|March|April|May|June|July|August|September|October|November|December)\s+\d{4}\b", "DATE", 90, CandidateFilter::None);
        add(r"\b(?:1[0-9]{3}|20[0-9]{2})\b", "DATE", 55, CandidateFilter::None);
        add(r"\b\d{1,2}:\d{2}(?::\d{2})?(?:\s*(?:AM|PM|am|pm|a\.m\.|p\.m\.))?\b|\b\d{1,2}\s*(?:AM|PM|am|pm)\b", "TIME", 91, CandidateFilter::None);
        add(r"\b\d+(?:[.,]\d+)?\s*(?:%|percent\b|per\s+cent\b)", "PERCENT", 91, CandidateFilter::None);
        add(r"(?:[$€£¥]\s*\d+(?:[.,]\d+)*(?:\s*(?:million|billion|thousand|trillion|k|m|bn))?|\b\d+(?:[.,]\d+)*(?:\s*(?:million|billion|thousand|trillion))?\s*(?:dollars?|euros?|pounds?|yuan|renminbi|USD|EUR|GBP|CNY|RMB|JPY)\b)", "MONEY", 92, CandidateFilter::None);
        add(r"\b\d+(?:\.\d+)?\s*(?:km|kilometers?|kg|grams?|GB|MB|TB|GHz|MHz|ms|seconds?|hours?|days?|weeks?|months?|years?|people|users|employees|customers|units?|million|billion|thousand)\b", "QUANTITY", 70, CandidateFilter::None);
        // Chinese patterns
        add(r"\d{4}年(?:\d{1,2}月)?(?:\d{1,2}日)?|\d{1,2}月\d{1,2}日|\d{4}/\d{1,2}/\d{1,2}", "DATE", 90, CandidateFilter::None);
        add(r"\d{1,2}(?:时|点)\d{1,2}分?", "TIME", 91, CandidateFilter::None);
        add(r"(?:百分之[零〇一二三四五六七八九十百千万亿点\d]+|\d+(?:\.\d+)?\s*[%％])", "PERCENT", 91, CandidateFilter::None);
        add(r"(?:[¥￥$€£]\s*\d+(?:\.\d+)?(?:\s*(?:万|亿|million|billion|k|m|bn))?|(?:人民币|美元|欧元|英镑|日元|港元|新台币)\s*\d+(?:\.\d+)?(?:\s*(?:万|亿))?(?:元)?|\d+(?:\.\d+)?\s*(?:万|亿)?(?:元|美元|欧元|英镑|日元|港元))", "MONEY", 92, CandidateFilter::None);
        add(r"《[^》]{1,40}》", "WORK_OF_ART", 88, CandidateFilter::WorkTitle);
        add(r"\d+(?:\.\d+)?\s*(?:万|亿)?(?:美元|元|人民币)", "MONEY", 89, CandidateFilter::None);
        specs
    });
    &SPECS
}

/// Normalize whitespace and trim a matched entity span, preserving byte offsets.
pub fn trimmed_span(text: &str, start: usize, end: usize) -> Option<(usize, usize, String)> {
    if start >= end || end > text.len() {
        return None;
    }
    let raw = text.get(start..end)?;
    let leading = raw.len() - raw.trim_start().len();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let trailing = raw.len() - raw.trim_end().len();
    Some((start + leading, end - trailing, trimmed.to_string()))
}

/// Character-safe context window (`±pad` chars) used in entity descriptions.
pub fn char_window(text: &str, start: usize, end: usize, pad: usize) -> String {
    if start >= end || end > text.len() {
        return String::new();
    }
    let before: String = text[..start].chars().rev().take(pad).collect::<String>().chars().rev().collect();
    let after: String = text[end..].chars().take(pad).collect();
    format!("{}{}{}", before, &text[start..end], after).trim().to_string()
}

/// Deterministic, sorted URL-free helper for `HashMap` keys of Chinese surnames.
pub fn zh_surname_set() -> &'static HashSet<char> {
    static SET: LazyLock<HashSet<char>> = LazyLock::new(|| ZH_SURNAMES.chars().collect());
    &SET
}

pub fn zh_bad_name_char_set() -> &'static HashSet<char> {
    static SET: LazyLock<HashSet<char>> = LazyLock::new(|| ZH_BAD_NAME_CHARS.chars().collect());
    &SET
}
