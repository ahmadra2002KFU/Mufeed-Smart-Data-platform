//! Internal business-card reader (decision #34): the alternative to OmniRoute, chosen with
//! `CARD_READER=internal`. Nothing leaves this server: no network call is made here.
//!
//! 1. PaddleOCR PP-OCRv5 models, PaddlePaddle's own ONNX files (Apache-2.0), find the text lines
//!    of the photo and read each line twice, with the Arabic reader and with the English reader.
//!    They run in Microsoft's ONNX Runtime, a library loaded at start-up (`ORT_DYLIB_PATH`).
//! 2. The rules below turn the lines into the card's fields: the Arabic reading is put back in
//!    reading order, pieces of one line are joined, then the email, the mobile, the entity (from
//!    the platform's list), the job title (from the list), the department and the names are found.
//!
//! The models folder (`CARD_OCR_MODELS`) holds the three models as published on
//! huggingface.co/PaddlePaddle, one folder each, unchanged:
//!   PP-OCRv5_mobile_det_onnx/         inference.onnx, inference.yml   finds the text lines
//!   arabic_PP-OCRv5_mobile_rec_onnx/  inference.onnx, inference.yml   reads Arabic, Latin, digits
//!   en_PP-OCRv5_mobile_rec_onnx/      inference.onnx, inference.yml   reads English
//! Each reader's character list is taken from its inference.yml.
//!
//! Quality is measured with `smart_directory --read-cards <folder>` (see `measure`).

use std::path::{Path, PathBuf};
use std::time::Instant;

use image::RgbImage;
use oar_ocr::core::{AdapterBuilder, ImageTaskInput, ModelAdapter, ModelSource};
use oar_ocr::domain::adapters::{TextRecognitionAdapter, TextRecognitionAdapterBuilder};
use oar_ocr::predictors::TextDetectionPredictor;
use oar_ocr::utils::BBoxCrop;
use yaml_rust2::{Yaml, YamlLoader};

use crate::text;
use crate::whatsapp::{Card, Lists};

const DETECTOR: &str = "PP-OCRv5_mobile_det";
const ARABIC: &str = "arabic_PP-OCRv5_mobile_rec";
const ENGLISH: &str = "en_PP-OCRv5_mobile_rec";

/// Readings less sure than this are dropped (the models give 0 to 1 per line).
const MIN_SCORE: f32 = 0.5;
/// How alike a printed name must be to a name in the platform's lists to be taken as that name
/// (1 = the same after normalisation; OCR often misses or confuses a letter).
const LIST_MATCH: f64 = 0.85;

// ---- settings and loading ---------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Settings {
    /// Folder of the three model folders (CARD_OCR_MODELS).
    pub models: PathBuf,
    /// ONNX Runtime library: onnxruntime.dll or libonnxruntime.so (ORT_DYLIB_PATH).
    pub runtime: PathBuf,
}

impl Settings {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Settings, String> {
        let value = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let missing: Vec<&str> = ["CARD_OCR_MODELS", "ORT_DYLIB_PATH"].into_iter().filter(|k| value(k).is_none()).collect();
        if !missing.is_empty() {
            return Err(format!("missing {}", missing.join(", ")));
        }
        Ok(Settings { models: value("CARD_OCR_MODELS").unwrap().into(), runtime: value("ORT_DYLIB_PATH").unwrap().into() })
    }
}

pub struct Reader {
    detector: TextDetectionPredictor,
    arabic: TextRecognitionAdapter,
    english: TextRecognitionAdapter,
}

impl Reader {
    /// Loads ONNX Runtime and the three models. Errors name the file at fault, never a photo.
    pub fn load(s: &Settings) -> Result<Reader, String> {
        if !s.runtime.is_file() {
            return Err(format!("ORT_DYLIB_PATH: no file at {}", s.runtime.display()));
        }
        ort::init_from(&s.runtime).map(drop).map_err(|e| format!("ONNX Runtime {}: {e}", s.runtime.display()))?;
        let (det, _) = model(&s.models, DETECTOR)?;
        let detector = TextDetectionPredictor::builder().build(det).map_err(|e| format!("{DETECTOR}: {e}"))?;
        Ok(Reader { detector, arabic: recognizer(&s.models, ARABIC)?, english: recognizer(&s.models, ENGLISH)? })
    }

    /// Reads one photo (JPEG, PNG, WebP or GIF) into the card's fields.
    pub fn read(&self, photo: &[u8], lists: &Lists) -> Result<Card, String> {
        let image = image::load_from_memory(photo).map_err(|e| format!("photo: {e}"))?.to_rgb8();
        Ok(fields(&assemble(self.pieces(image)?), lists))
    }

    /// The text pieces found in the photo, each read by the better-suited reader.
    fn pieces(&self, image: RgbImage) -> Result<Vec<Piece>, String> {
        let found = self.detector.predict(vec![image.clone()]).map_err(|e| format!("{DETECTOR}: {e}"))?;
        let boxes: Vec<_> = found.detections.into_iter().next().unwrap_or_default().into_iter().map(|d| d.bbox).collect();
        let (boxes, crops): (Vec<_>, Vec<RgbImage>) = boxes
            .iter()
            .zip(BBoxCrop::batch_crop_rotated_bounding_boxes(&image, &boxes))
            .filter_map(|(b, crop)| crop.ok().map(|c| (b, c)))
            .unzip();
        if crops.is_empty() {
            return Ok(Vec::new());
        }
        let ar = self.arabic.execute(ImageTaskInput::new(crops.clone()), None).map_err(|e| format!("{ARABIC}: {e}"))?;
        let en = self.english.execute(ImageTaskInput::new(crops), None).map_err(|e| format!("{ENGLISH}: {e}"))?;
        let mut pieces = Vec::new();
        for (i, b) in boxes.iter().enumerate() {
            let (Some(ar_text), Some(en_text)) = (ar.texts.get(i), en.texts.get(i)) else { continue };
            let (ar_score, en_score) = (ar.scores.get(i).copied().unwrap_or(0.0), en.scores.get(i).copied().unwrap_or(0.0));
            // Only the Arabic reader knows Arabic letters, so any Arabic letter decides for it.
            // Otherwise the line is Latin text or digits: the surer of the two readings.
            let (reading, score) = if text::has_arabic(ar_text) {
                (visual_to_logical(ar_text), ar_score)
            } else if en_score >= ar_score {
                (en_text.clone(), en_score)
            } else {
                (ar_text.clone(), ar_score)
            };
            let reading = text::clean(&reading);
            if score < MIN_SCORE || reading.is_empty() {
                continue;
            }
            pieces.push(Piece { text: reading, left: b.x_min(), right: b.x_max(), top: b.y_min(), bottom: b.y_max() });
        }
        Ok(pieces)
    }
}

/// The model file of one model folder, after checking that the folder holds that model.
fn model(dir: &Path, name: &str) -> Result<(PathBuf, Yaml), String> {
    let folder = dir.join(format!("{name}_onnx"));
    let onnx = folder.join("inference.onnx");
    let yml = folder.join("inference.yml");
    if !onnx.is_file() || !yml.is_file() {
        return Err(format!("CARD_OCR_MODELS: {} needs inference.onnx and inference.yml", folder.display()));
    }
    let text = std::fs::read_to_string(&yml).map_err(|e| format!("{}: {e}", yml.display()))?;
    let doc = YamlLoader::load_from_str(&text).map_err(|e| format!("{}: {e}", yml.display()))?.into_iter().next().unwrap_or(Yaml::Null);
    let found = doc["Global"]["model_name"].as_str().unwrap_or_default();
    if found != name {
        return Err(format!("{}: model_name is «{found}», expected «{name}»", yml.display()));
    }
    Ok((onnx, doc))
}

fn recognizer(dir: &Path, name: &str) -> Result<TextRecognitionAdapter, String> {
    let (onnx, doc) = model(dir, name)?;
    let chars = character_list(&doc).map_err(|e| format!("{name}: {e}"))?;
    TextRecognitionAdapterBuilder::new()
        .character_dict(chars)
        .build(ModelSource::Path(onnx))
        .map_err(|e| format!("{name}: {e}"))
}

/// The reader's characters, in model order (`PostProcess.character_dict` of inference.yml).
fn character_list(doc: &Yaml) -> Result<Vec<String>, String> {
    let list = doc["PostProcess"]["character_dict"].as_vec().ok_or("inference.yml has no PostProcess.character_dict")?;
    list.iter()
        .map(|c| match c {
            Yaml::String(s) | Yaml::Real(s) => Ok(s.clone()),
            Yaml::Integer(i) => Ok(i.to_string()),
            Yaml::Boolean(b) => Ok(b.to_string()),
            other => Err(format!("unexpected character entry {other:?}")),
        })
        .collect()
}

// ---- from pieces to lines ---------------------------------------------------------------------

/// One detected text box and its reading (in reading order).
#[derive(Clone, Debug)]
pub struct Piece {
    pub text: String,
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

/// A printed line: the pieces of one row and one script, joined.
#[derive(Clone, Debug)]
pub struct Line {
    pub text: String,
    pub arabic: bool,
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
    /// Text height (the mean of its pieces): the font size, to tell the name from smaller lines.
    pub height: f32,
}

/// The Arabic reader gives a line in visual order, as printed from left to right. In reading
/// order the runs of left-to-right text (Latin letters and digits, with the marks between them, as
/// in an email, a number or «IT») keep their order; the rest is reversed, brackets mirrored.
pub fn visual_to_logical(visual: &str) -> String {
    let c: Vec<char> = visual.chars().collect();
    let strong = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}');
    let inner = |ch: char| matches!(ch, ' ' | '.' | '@' | '_' | '-' | '+' | '/' | ':' | ',' | '%' | '&' | '\'' | '#' | '(' | ')');
    let ltr: Vec<bool> = (0..c.len())
        .map(|i| {
            strong(c[i])
                || (inner(c[i])
                    && c[..i].iter().rev().find(|&&x| !inner(x)).is_some_and(|&x| strong(x))
                    && c[i + 1..].iter().find(|&&x| !inner(x)).is_some_and(|&x| strong(x)))
        })
        .collect();
    let mut runs: Vec<(bool, Vec<char>)> = Vec::new();
    for (&ch, &l) in c.iter().zip(&ltr) {
        match runs.last_mut() {
            Some((run_ltr, run)) if *run_ltr == l => run.push(ch),
            _ => runs.push((l, vec![ch])),
        }
    }
    runs.iter()
        .rev()
        .map(|(l, run)| if *l { run.iter().collect::<String>() } else { run.iter().rev().map(|&ch| mirror(ch)).collect() })
        .collect()
}

fn mirror(ch: char) -> char {
    match ch {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        other => other,
    }
}

/// Joins the pieces of each printed line: the same script, the same row, close to each other.
/// Arabic pieces are joined from right to left, Latin pieces from left to right.
pub fn assemble(mut pieces: Vec<Piece>) -> Vec<Line> {
    pieces.sort_by(|a, b| a.top.total_cmp(&b.top).then(a.left.total_cmp(&b.left)));
    let mut groups: Vec<Vec<Piece>> = Vec::new();
    for p in pieces {
        let arabic = text::has_arabic(&p.text);
        let h = p.bottom - p.top;
        let row = groups.iter_mut().find(|g| {
            let (top, bottom) = (g.iter().map(|x| x.top).fold(f32::MAX, f32::min), g.iter().map(|x| x.bottom).fold(f32::MIN, f32::max));
            let (left, right) = (g.iter().map(|x| x.left).fold(f32::MAX, f32::min), g.iter().map(|x| x.right).fold(f32::MIN, f32::max));
            let gh = g.iter().map(|x| x.bottom - x.top).sum::<f32>() / g.len() as f32;
            let overlap = bottom.min(p.bottom) - top.max(p.top);
            let gap = (p.left - right).max(left - p.right).max(0.0);
            text::has_arabic(&g[0].text) == arabic && overlap >= 0.6 * h.min(gh) && gap <= 1.5 * h.max(gh)
        });
        match row {
            Some(g) => g.push(p),
            None => groups.push(vec![p]),
        }
    }
    let mut lines: Vec<Line> = groups
        .into_iter()
        .map(|mut g| {
            let arabic = text::has_arabic(&g[0].text);
            if arabic {
                g.sort_by(|a, b| b.right.total_cmp(&a.right));
            } else {
                g.sort_by(|a, b| a.left.total_cmp(&b.left));
            }
            Line {
                text: g.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join(" "),
                arabic,
                left: g.iter().map(|x| x.left).fold(f32::MAX, f32::min),
                right: g.iter().map(|x| x.right).fold(f32::MIN, f32::max),
                top: g.iter().map(|x| x.top).fold(f32::MAX, f32::min),
                bottom: g.iter().map(|x| x.bottom).fold(f32::MIN, f32::max),
                height: g.iter().map(|x| x.bottom - x.top).sum::<f32>() / g.len() as f32,
            }
        })
        .collect();
    lines.sort_by(|a, b| a.top.total_cmp(&b.top));
    lines
}

// ---- from lines to fields ---------------------------------------------------------------------

// Words that tell what a line is. Matched after normalisation (text::normalize), with or without
// the Arabic article «ال». Arabic organisation words also match the start of a word, because the
// reader sometimes misses the space after them («مؤسسةتجريبية»).
const ORG_AR: &[&str] = &[
    "وزارة", "هيئة", "شركة", "مؤسسة", "جامعة", "مستشفى", "بنك", "مصرف", "مجموعة", "مركز", "صندوق", "أمانة",
    "بلدية", "كلية", "مجلس", "جمعية", "مدينة", "معهد", "أكاديمية", "مستشفيات", "مصنع",
];
const ORG_EN: &[&str] = &[
    "ministry", "authority", "company", "co", "corp", "corporation", "bank", "university", "hospital", "group",
    "center", "centre", "fund", "est", "establishment", "inc", "ltd", "llc", "council", "municipality", "agency",
    "holding", "institute", "college", "commission", "foundation", "academy", "factory",
];
// Arabic titles start with one of these words (several are also given names, so only the first
// word counts).
const TITLE_AR: &[&str] = &[
    "مدير", "رئيس", "نائب", "مستشار", "مشرف", "أخصائي", "مهندس", "وكيل", "مساعد", "عضو", "محاسب", "محلل", "منسق",
    "مسؤول", "كبير", "قائد", "ممثل", "مطور", "محامي", "سكرتير", "مدقق", "خبير", "باحث", "أمين",
];
const TITLE_EN: &[&str] = &[
    "director", "manager", "head", "chief", "ceo", "cio", "cto", "cfo", "coo", "cso", "president", "vp", "vice",
    "advisor", "adviser", "consultant", "officer", "lead", "engineer", "specialist", "supervisor", "executive",
    "analyst", "coordinator", "secretary", "partner", "founder", "chairman", "representative", "senior",
    "associate", "assistant", "expert", "researcher",
];
const DEPT_AR: &[&str] = &["إدارة", "قسم", "وكالة", "عمادة", "قطاع", "مكتب", "شعبة", "وحدة", "مديرية", "إدارات"];
const DEPT_EN: &[&str] = &["department", "division", "unit", "office", "sector", "directorate", "dept"];
/// Words and phrases of contact and address lines. «صب» is «ص.ب» (P.O. box) read without its
/// dot or space.
const CONTACT_WORDS: &[&str] = &[
    "هاتف", "جوال", "موبايل", "فاكس", "بريد", "تلفون", "تحويلة", "صب", "www", "http", "https", "tel", "phone", "mobile",
    "mob", "cell", "fax", "email", "mail", "box", "ksa", "ext", "website", "web",
];
const CONTACT_PHRASES: &[&str] = &["ص ب", "صندوق بريد", "المملكة العربية السعودية", "الرمز البريدي", "saudi arabia", "p o box", "po box"];
/// One-letter labels at the start of a contact line: «M: 05…», «T: 011…», «E: …», «F: …», «ت: …», «ج: …».
const CONTACT_LABELS: &[&str] = &["m", "t", "e", "f", "p", "ت", "ج", "ف", "م", "هـ"];
/// Labels that mark the mobile number among several numbers.
const MOBILE_LABELS: &[&str] = &["جوال", "موبايل", "mobile", "mob", "cell", "m", "ج"];

fn words(s: &str) -> Vec<String> {
    text::normalize(s).split(' ').filter(|w| !w.is_empty()).map(String::from).collect()
}

/// The word without the Arabic article.
fn bare(w: &str) -> &str {
    w.strip_prefix("ال").filter(|r| r.chars().count() >= 2).unwrap_or(w)
}

fn is_word(w: &str, list: &[&str]) -> bool {
    list.iter().any(|k| {
        let k = text::normalize(k);
        w == k || bare(w) == k
    })
}

fn starts_with_word(w: &str, list: &[&str]) -> bool {
    list.iter().any(|k| {
        let k = text::normalize(k);
        k.chars().count() >= 3 && (w.starts_with(&k) || bare(w).starts_with(&k))
    })
}

fn has_phrase(norm: &str, phrases: &[&str]) -> bool {
    let line = format!(" {norm} ");
    phrases.iter().any(|p| line.contains(&format!(" {} ", text::normalize(p))))
}

/// How alike two texts are after normalisation: 1 is the same, 0 is nothing alike.
fn similarity(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (text::normalize(a).chars().collect(), text::normalize(b).chars().collect());
    let longest = a.len().max(b.len());
    if longest == 0 {
        return 0.0;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != cb)).min(row[j] + 1).min(above + 1);
            diagonal = above;
        }
    }
    1.0 - row[b.len()] as f64 / longest as f64
}

/// How well a line names `name`: 1 when it holds the whole name, else how alike they are.
fn match_score(line: &str, name: &str) -> f64 {
    let (l, n) = (text::normalize(line), text::normalize(name));
    if n.is_empty() {
        0.0
    } else if format!(" {l} ").contains(&format!(" {n} ")) {
        1.0
    } else {
        similarity(&l, &n)
    }
}

fn find_email(s: &str) -> Option<String> {
    let c: Vec<char> = s.chars().collect();
    let at = c.iter().position(|&x| x == '@')?;
    let local = |x: char| x.is_ascii_alphanumeric() || matches!(x, '.' | '_' | '%' | '+' | '-');
    let domain = |x: char| x.is_ascii_alphanumeric() || matches!(x, '.' | '-');
    let start = (0..at).rev().take_while(|&i| local(c[i])).last()?;
    let end = (at + 1..c.len()).take_while(|&i| domain(c[i])).last()?;
    let found: String = c[start..=end].iter().collect::<String>().trim_matches('.').to_lowercase();
    let (_, host) = found.split_once('@')?;
    let tld = host.rsplit('.').next().unwrap_or_default();
    (host.contains('.') && tld.len() >= 2 && tld.chars().all(|x| x.is_ascii_alphabetic())).then_some(found)
}

/// A Saudi mobile in the line, as 05XXXXXXXX. The digit groups are tried as read and in reverse
/// order too: a number printed inside Arabic text may show its groups from right to left.
fn find_mobile(s: &str) -> Option<String> {
    let normalized = text::normalize(s);
    let groups: Vec<&str> = normalized.split(|x: char| !x.is_ascii_digit()).filter(|g| !g.is_empty()).collect();
    for len in (1..=groups.len().min(5)).rev() {
        for start in 0..=groups.len() - len {
            let window = &groups[start..start + len];
            let reversed: Vec<&str> = window.iter().rev().copied().collect();
            for candidate in [window.concat(), reversed.concat()] {
                if let Ok(n) = text::mobile(&candidate)
                    && n.len() == 12
                    && n.starts_with("9665")
                {
                    return Some(text::display_mobile(&n));
                }
            }
        }
    }
    None
}

fn is_contact(line: &Line) -> bool {
    let w = words(&line.text);
    let norm = w.join(" ");
    let digits = norm.chars().filter(char::is_ascii_digit).count();
    line.text.contains('@')
        || digits >= 7
        || w.iter().any(|x| is_word(x, CONTACT_WORDS))
        || has_phrase(&norm, CONTACT_PHRASES)
        || w.first().is_some_and(|x| CONTACT_LABELS.contains(&x.as_str()) && digits > 0)
}

fn is_org(line: &Line) -> bool {
    let w = words(&line.text);
    if line.arabic { w.iter().any(|x| is_word(x, ORG_AR) || starts_with_word(x, ORG_AR)) } else { w.iter().any(|x| is_word(x, ORG_EN)) }
}

fn is_title(line: &Line) -> bool {
    let w = words(&line.text);
    if line.arabic { w.first().is_some_and(|x| is_word(x, TITLE_AR)) } else { w.iter().any(|x| is_word(x, TITLE_EN)) }
}

fn is_department(line: &Line) -> bool {
    let w = words(&line.text);
    if line.arabic { w.first().is_some_and(|x| is_word(x, DEPT_AR)) } else { w.iter().any(|x| is_word(x, DEPT_EN)) }
}

/// A line that can be a person's name: 2 to 6 words of letters, no digits, no line-type word.
fn name_like(line: &Line, min_words: usize) -> bool {
    let n = words(&line.text).len();
    let letters = line.text.chars().all(|c| c.is_alphabetic() || matches!(c, ' ' | '.' | '-' | '\'' | '\u{064B}'..='\u{065F}'));
    let script_ok = if line.arabic { !line.text.chars().any(|c| c.is_ascii_alphabetic()) } else { !text::has_arabic(&line.text) };
    letters && script_ok && (min_words..=6).contains(&n) && !is_org(line) && !is_title(line) && !is_department(line) && !is_contact(line)
}

/// The line just under `a`, in the same script, the same size and the same alignment: the rest of
/// a name or an entity printed on two lines.
fn continues(a: &Line, b: &Line) -> bool {
    let h = a.height.max(b.height);
    let gap = b.top - a.bottom;
    let aligned = if a.arabic { (a.right - b.right).abs() <= h } else { (a.left - b.left).abs() <= h };
    a.arabic == b.arabic && gap > -0.3 * h && gap < 0.8 * h && (a.height - b.height).abs() <= 0.25 * h && aligned
}

/// The card's fields from its lines. Nothing is invented: a field not found stays empty. The
/// sector is left empty, as with the model when the entity is in the platform's list.
pub fn fields(lines: &[Line], lists: &Lists) -> Card {
    // Email and mobile: by their shape, anywhere. A labelled mobile line comes first.
    let labelled = |l: &&Line| words(&l.text).iter().any(|w| MOBILE_LABELS.contains(&w.as_str()));
    let mut card = Card {
        email: lines.iter().find_map(|l| find_email(&l.text)).unwrap_or_default(),
        mobile: lines.iter().filter(labelled).chain(lines.iter()).find_map(|l| find_mobile(&l.text)).unwrap_or_default(),
        ..Card::default()
    };
    // Contact and address lines are never a name, an entity or a title.
    let mut used: Vec<bool> = lines.iter().map(is_contact).collect();

    // Entity: the best match in the platform's list (a line, or a line and the one under it);
    // otherwise the line with an organisation word, Arabic first, as printed.
    let mut best: Option<(f64, usize, Vec<usize>)> = None; // score, entity, lines
    for i in (0..lines.len()).filter(|&i| !used[i]) {
        let mut spans = vec![(lines[i].text.clone(), vec![i])];
        if let Some(j) = (i + 1..lines.len()).find(|&j| !used[j] && continues(&lines[i], &lines[j])) {
            spans.push((format!("{} {}", lines[i].text, lines[j].text), vec![i, j]));
        }
        for (span, at) in spans {
            for (e, (name, aliases)) in lists.entities.iter().enumerate() {
                let score = std::iter::once(name.as_str()).chain(text::split_aliases(aliases)).map(|n| match_score(&span, n)).fold(0.0, f64::max);
                let better = match &best {
                    None => true,
                    Some((s, _, prev)) => score > *s || (score == *s && lines[at[0]].arabic && !lines[prev[0]].arabic),
                };
                if score >= LIST_MATCH && better {
                    best = Some((score, e, at.clone()));
                }
            }
        }
    }
    if let Some((_, e, _)) = &best {
        let (name, aliases) = &lists.entities[*e];
        card.entity = name.clone();
        // Every line naming that entity (the Arabic and the English name) is used.
        for (i, l) in lines.iter().enumerate() {
            let names = std::iter::once(name.as_str()).chain(text::split_aliases(aliases));
            if names.map(|n| match_score(&l.text, n)).fold(0.0, f64::max) >= LIST_MATCH {
                used[i] = true;
            }
        }
        if let Some((_, _, at)) = &best {
            at.iter().for_each(|&i| used[i] = true);
        }
    } else if let Some(i) = pick(lines, &used, |l| is_org(l) && !is_title(l)) {
        used[i] = true;
        card.entity = lines[i].text.clone();
        // The rest of an entity printed on two lines; never a line that can be the person's name
        // (on many cards the name comes right under the entity).
        let rest = |j: usize| {
            let l = &lines[j];
            !used[j] && continues(&lines[i], l) && words(&l.text).len() <= 3 && !is_title(l) && !is_department(l) && !name_like(l, 2)
        };
        if let Some(j) = (i + 1..lines.len()).find(|&j| rest(j)) {
            used[j] = true;
            card.entity = format!("{} {}", card.entity, lines[j].text);
        }
    }

    // Job title: the line most like a title of the list (the whole line: «نائب مدير المشتريات» is
    // not «مدير المشتريات»), else a line that reads as a title; Arabic first.
    let listed = (0..lines.len())
        .filter(|&i| !used[i])
        .flat_map(|i| lists.titles.iter().map(move |t| (i, t)))
        .map(|(i, t)| (similarity(&lines[i].text, t), i, t))
        .filter(|(s, _, _)| *s >= LIST_MATCH)
        .max_by(|a, b| a.0.total_cmp(&b.0).then(lines[a.1].arabic.cmp(&lines[b.1].arabic)));
    if let Some((_, i, t)) = listed {
        used[i] = true;
        card.title = t.clone();
    } else if let Some(i) = pick(lines, &used, is_title) {
        used[i] = true;
        card.title = lines[i].text.clone();
    }

    // Department: a line that starts with a unit word; Arabic first.
    if let Some(i) = pick(lines, &used, |l| is_department(l) && !is_title(l)) {
        used[i] = true;
        card.department = lines[i].text.clone();
    }

    // Names: the largest name-like line of each script; a Latin name may go on to the next line.
    for arabic in [true, false] {
        let candidates = (0..lines.len()).filter(|&i| !used[i] && lines[i].arabic == arabic);
        let chosen = candidates
            .filter(|&i| {
                name_like(&lines[i], 2)
                    || (name_like(&lines[i], 1) && (i + 1..lines.len()).any(|j| !used[j] && continues(&lines[i], &lines[j]) && name_like(&lines[j], 1)))
            })
            .max_by(|&a, &b| lines[a].height.total_cmp(&lines[b].height).then(lines[b].top.total_cmp(&lines[a].top)));
        let Some(i) = chosen else { continue };
        used[i] = true;
        let mut name = lines[i].text.clone();
        if words(&name).len() <= 3
            && let Some(j) = (i + 1..lines.len()).find(|&j| !used[j] && continues(&lines[i], &lines[j]) && name_like(&lines[j], 1) && words(&lines[j].text).len() <= 2)
        {
            used[j] = true;
            name = format!("{name} {}", lines[j].text);
        }
        if arabic {
            card.name_ar = name;
        } else {
            card.name_en = name;
        }
    }

    let named = !card.name_ar.is_empty() || !card.name_en.is_empty();
    card.is_business_card = !card.email.is_empty() || !card.mobile.is_empty() || (named && (!card.entity.is_empty() || !card.title.is_empty()));
    card
}

/// The first line meeting `test` that is not used yet, Arabic lines before Latin ones.
fn pick(lines: &[Line], used: &[bool], test: impl Fn(&Line) -> bool) -> Option<usize> {
    let open = |arabic: bool| (0..lines.len()).find(|&i| !used[i] && lines[i].arabic == arabic && test(&lines[i]));
    open(true).or_else(|| open(false))
}

// ---- measuring quality ------------------------------------------------------------------------

/// The fields measured, as columns of truth.xlsx (header row: file and these names).
const MEASURED: &[&str] = &["name_ar", "name_en", "entity", "title", "department", "mobile", "email"];

fn field<'a>(card: &'a Card, name: &str) -> &'a str {
    match name {
        "name_ar" => &card.name_ar,
        "name_en" => &card.name_en,
        "entity" => &card.entity,
        "title" => &card.title,
        "department" => &card.department,
        "mobile" => &card.mobile,
        "email" => &card.email,
        _ => "",
    }
}

/// The same value for the directory: names and words compared normalised, mobiles as stored.
fn same(name: &str, read: &str, truth: &str) -> bool {
    match name {
        "mobile" => text::mobile(read).ok().is_some_and(|r| text::mobile(truth).ok() == Some(r)),
        "email" => read.trim().eq_ignore_ascii_case(truth.trim()),
        _ => text::normalize(read) == text::normalize(truth),
    }
}

/// Reads every photo of `folder` (JPEG, PNG, WebP) and, when the folder has truth.xlsx (the correct
/// values, one row per photo), compares. Writes readings.xlsx in the folder (what was read, and
/// each comparison) and returns a summary with counts and times only: no name or number from the
/// cards, so it can be shown or shared without the cards' data.
pub fn measure(reader: &Reader, lists: &Lists, folder: &Path) -> Result<String, String> {
    use calamine::{Data, Reader as _, open_workbook_auto};
    let mut photos: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|e| format!("{}: {e}", folder.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()).is_some_and(|x| ["jpg", "jpeg", "png", "webp"].contains(&x.to_lowercase().as_str())))
        .collect();
    photos.sort();
    if photos.is_empty() {
        return Err(format!("{}: no JPEG, PNG or WebP photos", folder.display()));
    }

    // truth.xlsx: first sheet, header row with «file» and the measured field names.
    let mut truth: std::collections::HashMap<String, std::collections::HashMap<String, String>> = Default::default();
    let truth_file = folder.join("truth.xlsx");
    if truth_file.is_file() {
        let mut wb = open_workbook_auto(&truth_file).map_err(|e| format!("{}: {e}", truth_file.display()))?;
        let sheet = wb.worksheet_range_at(0).ok_or("truth.xlsx has no sheet")?.map_err(|e| format!("truth.xlsx: {e}"))?;
        let mut rows = sheet.rows();
        let header: Vec<String> = rows.next().unwrap_or_default().iter().map(|c| c.to_string().trim().to_string()).collect();
        let file_col = header.iter().position(|h| h == "file").ok_or("truth.xlsx: no «file» column")?;
        for row in rows {
            let cell = |i: usize| match row.get(i) {
                Some(Data::Float(f)) if f.fract() == 0.0 => format!("{f:.0}"),
                Some(c) => c.to_string().trim().to_string(),
                None => String::new(),
            };
            let values = header.iter().enumerate().map(|(i, h)| (h.clone(), cell(i))).collect();
            truth.insert(cell(file_col), values);
        }
    }

    let mut book = rust_xlsxwriter::Workbook::new();
    let sheet = book.add_worksheet();
    let bold = rust_xlsxwriter::Format::new().set_bold();
    let mut col = 0u16;
    let mut head = |s: &str| {
        let c = col;
        col += 1;
        (c, s.to_string())
    };
    let mut header = vec![head("file"), head("ms"), head("is_business_card")];
    for f in MEASURED {
        header.push(head(f));
        if !truth.is_empty() {
            header.push(head(&format!("{f} (truth)")));
            header.push(head(&format!("{f} ok")));
        }
    }
    for (c, h) in &header {
        sheet.write_string_with_format(0, *c, h, &bold).map_err(|e| e.to_string())?;
    }

    let (mut printed, mut correct, mut extra) = (vec![0usize; MEASURED.len()], vec![0usize; MEASURED.len()], vec![0usize; MEASURED.len()]);
    let (mut times, mut not_cards, mut without_truth) = (Vec::new(), 0usize, 0usize);
    for (r, photo) in photos.iter().enumerate() {
        let row = (r + 1) as u32;
        let name = photo.file_name().unwrap_or_default().to_string_lossy().to_string();
        let bytes = std::fs::read(photo).map_err(|e| format!("{name}: {e}"))?;
        let started = Instant::now();
        let card = reader.read(&bytes, lists).map_err(|e| format!("{name}: {e}"))?;
        let ms = started.elapsed().as_millis();
        times.push(ms);
        not_cards += usize::from(!card.is_business_card);
        put(sheet, row, 0, &name)?;
        sheet.write_number(row, 1, ms as f64).map_err(|e| e.to_string())?;
        put(sheet, row, 2, if card.is_business_card { "yes" } else { "no" })?;
        let expected = truth.get(&name);
        without_truth += usize::from(!truth.is_empty() && expected.is_none());
        let mut c = 3u16;
        for (k, f) in MEASURED.iter().enumerate() {
            let read = field(&card, f);
            put(sheet, row, c, read)?;
            c += 1;
            if truth.is_empty() {
                continue;
            }
            let want = expected.and_then(|t| t.get(*f)).map(String::as_str).unwrap_or_default();
            put(sheet, row, c, want)?;
            if expected.is_some() {
                if want.is_empty() {
                    extra[k] += usize::from(!read.is_empty());
                } else {
                    printed[k] += 1;
                    let ok = same(f, read, want);
                    correct[k] += usize::from(ok);
                    put(sheet, row, c + 1, if ok { "✓" } else { "✗" })?;
                }
            }
            c += 2;
        }
    }
    let out = folder.join("readings.xlsx");
    book.save(&out).map_err(|e| format!("{}: {e}", out.display()))?;

    times.sort();
    let mean = times.iter().sum::<u128>() / times.len() as u128;
    let mut report = format!(
        "photos: {}   not read as a card: {not_cards}\ntime per photo: mean {mean} ms, slowest {} ms\n",
        photos.len(),
        times.last().copied().unwrap_or(0)
    );
    if truth.is_empty() {
        report += "no truth.xlsx: nothing compared\n";
    } else {
        report += "field         correct / printed       extra (read, not printed)\n";
        for (k, f) in MEASURED.iter().enumerate() {
            let pct = if printed[k] == 0 { 0.0 } else { 100.0 * correct[k] as f64 / printed[k] as f64 };
            report += &format!("{f:<13} {:>3} / {:<3} {pct:>5.1}%   {}\n", correct[k], printed[k], extra[k]);
        }
        let (c, p) = (correct.iter().sum::<usize>(), printed.iter().sum::<usize>());
        report += &format!("all fields    {c:>3} / {p:<3} {:>5.1}%\n", if p == 0 { 0.0 } else { 100.0 * c as f64 / p as f64 });
        if without_truth > 0 {
            report += &format!("photos without a truth row: {without_truth}\n");
        }
    }
    report += &format!("details: {}\n", out.display());
    Ok(report)
}

fn put(sheet: &mut rust_xlsxwriter::Worksheet, row: u32, col: u16, value: &str) -> Result<(), String> {
    sheet.write_string(row, col, value).map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists() -> Lists {
        Lists {
            entities: vec![
                ("وزارة تجريبية للخدمات".into(), "الوزارة التجريبية".into()),
                ("شركة الطاقة التجريبية".into(), "Demo Energy Co".into()),
            ],
            sectors: vec![],
            titles: vec!["الرئيس التنفيذي".into(), "مدير تقنية المعلومات".into(), "مدير المشتريات".into()],
        }
    }

    fn line(text: &str, top: f32, height: f32, left: f32, right: f32) -> Line {
        Line { text: text.into(), arabic: text::has_arabic(text), left, right, top, bottom: top + height, height }
    }

    #[test]
    fn arabic_readings_are_put_in_reading_order() {
        assert_eq!(visual_to_logical("تامدخلل ةيبيرجت ةرازو"), "وزارة تجريبية للخدمات");
        assert_eq!(visual_to_logical("050 123 4501 :لاوج"), "جوال: 050 123 4501");
        assert_eq!(visual_to_logical("k.almutairi@example.com :ديربلا"), "البريد: k.almutairi@example.com");
        assert_eq!(visual_to_logical("IT ريدم"), "مدير IT");
        assert_eq!(visual_to_logical("(ةيبرعلا)"), "(العربية)");
        assert_eq!(visual_to_logical("Demo Energy Co"), "Demo Energy Co");
    }

    #[test]
    fn pieces_of_a_row_join_by_script_and_direction() {
        let p = |t: &str, left: f32, right: f32, top: f32| Piece { text: t.into(), left, right, top, bottom: top + 30.0 };
        let lines = assemble(vec![
            p("الشمري", 600.0, 780.0, 130.0),
            p("ماجد صالح", 775.0, 990.0, 128.0),
            p("of Demo Services", 176.0, 436.0, 46.0),
            p("Ministry", 57.0, 191.0, 47.0),
            p("وزارة تجريبية للخدمات", 790.0, 990.0, 41.0),
            p("مدير المشاريع", 800.0, 990.0, 200.0),
        ]);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["وزارة تجريبية للخدمات", "Ministry of Demo Services", "ماجد صالح الشمري", "مدير المشاريع"]);
    }

    #[test]
    fn bilingual_card_fields() {
        let lines = vec![
            line("Demo Energy Co", 47.0, 35.0, 47.0, 294.0),
            line("شركة الطاقة التجريبية", 50.0, 30.0, 796.0, 1002.0),
            line("Faisal Mohammed", 126.0, 45.0, 48.0, 415.0),
            line("فيصل محمد الدوسري", 136.0, 42.0, 720.0, 1002.0),
            line("Aldossary", 171.0, 45.0, 46.0, 257.0),
            line("الرئيس التنفيذي", 198.0, 28.0, 863.0, 1005.0),
            line("Chief Executive Officer", 225.0, 30.0, 47.0, 337.0),
            line("هاتف: +1034 342 11 966", 486.0, 24.0, 813.0, 1002.0),
            line("M: 0561234503", 486.0, 26.0, 48.0, 219.0),
            line("الخبر - المملكة العربية السعودية", 523.0, 24.0, 784.0, 1002.0),
            line("E: f.aldossary@example.com", 524.0, 26.0, 47.0, 364.0),
        ];
        let c = fields(&lines, &lists());
        assert!(c.is_business_card);
        assert_eq!(c.entity, "شركة الطاقة التجريبية");
        assert_eq!(c.title, "الرئيس التنفيذي");
        assert_eq!(c.name_ar, "فيصل محمد الدوسري");
        assert_eq!(c.name_en, "Faisal Mohammed Aldossary");
        assert_eq!(c.mobile, "0561234503");
        assert_eq!(c.email, "f.aldossary@example.com");
        assert_eq!(c.department, "");
    }

    #[test]
    fn unknown_entity_department_and_reversed_mobile() {
        let lines = vec![
            line("شركة النخبة للتطوير العقاري", 44.0, 30.0, 696.0, 992.0),
            line("محمد حسن الغامدي", 136.0, 42.0, 699.0, 995.0),
            line("مدير المبيعات", 203.0, 28.0, 877.0, 996.0),
            line("إدارة المبيعات", 245.0, 24.0, 894.0, 996.0),
            // A mobile shown inside Arabic text, its groups from right to left.
            line("جوال: 4507 334 053", 311.0, 24.0, 843.0, 994.0),
            line("الدمام ص.ب 69759", 387.0, 24.0, 845.0, 995.0),
        ];
        let c = fields(&lines, &lists());
        assert_eq!(c.entity, "شركة النخبة للتطوير العقاري");
        assert_eq!(c.title, "مدير المبيعات");
        assert_eq!(c.department, "إدارة المبيعات");
        assert_eq!(c.name_ar, "محمد حسن الغامدي");
        assert_eq!((c.name_en.as_str(), c.mobile.as_str(), c.email.as_str()), ("", "0533344507", ""));
        assert!(c.is_business_card);
    }

    #[test]
    fn the_name_under_an_unknown_entity_stays_the_name() {
        let lines = vec![
            line("شركة الرواد للحلول التقنية", 185.0, 40.0, 917.0, 1223.0),
            line("أروى منصور العسيري", 228.0, 44.0, 904.0, 1217.0),
            line("مدير تطوير الأعمال", 362.0, 30.0, 1018.0, 1216.0),
            line("الدمام صب", 557.0, 26.0, 1019.0, 1205.0),
        ];
        let c = fields(&lines, &lists());
        assert_eq!((c.entity.as_str(), c.name_ar.as_str()), ("شركة الرواد للحلول التقنية", "أروى منصور العسيري"));
        // An entity printed on two lines is still joined when its second line is not a name.
        let wrapped = vec![
            line("مؤسسة تجريبية للخدمات", 207.0, 40.0, 826.0, 1192.0),
            line("اللوجستية", 250.0, 40.0, 1032.0, 1190.0),
            line("أمل يوسف البلوي", 321.0, 44.0, 829.0, 1190.0),
        ];
        let c = fields(&wrapped, &lists());
        assert_eq!((c.entity.as_str(), c.name_ar.as_str()), ("مؤسسة تجريبية للخدمات اللوجستية", "أمل يوسف البلوي"));
    }

    #[test]
    fn a_misread_letter_still_matches_the_lists() {
        let lines = vec![
            line("وزارة تجريبيه للخدمت", 40.0, 30.0, 700.0, 990.0),
            line("خالد سعد المطيري", 140.0, 42.0, 700.0, 990.0),
            line("مدير تقنيه المعلومت", 220.0, 28.0, 700.0, 990.0),
        ];
        let c = fields(&lines, &lists());
        assert_eq!((c.entity.as_str(), c.title.as_str()), ("وزارة تجريبية للخدمات", "مدير تقنية المعلومات"));
        assert_eq!(c.name_ar, "خالد سعد المطيري");
    }

    #[test]
    fn nothing_readable_is_not_a_card() {
        assert!(!fields(&[], &lists()).is_business_card);
        let c = fields(&[line("قهوة عربية", 10.0, 40.0, 0.0, 300.0)], &lists());
        assert!(!c.is_business_card);
        assert_eq!(c.entity, "");
    }

    #[test]
    fn emails_and_mobiles_by_shape() {
        assert_eq!(find_email("البريدreem.s@example.com").as_deref(), Some("reem.s@example.com"));
        assert_eq!(find_email("E: Naif.H@Example.com.").as_deref(), Some("naif.h@example.com"));
        assert_eq!(find_email("a@b"), None);
        assert_eq!(find_mobile("Mobile: +966 55 234 5602").as_deref(), Some("0552345602"));
        assert_eq!(find_mobile("جوال: ٠٥٠٥٦٧٨٩٠٤").as_deref(), Some("0505678904"));
        assert_eq!(find_mobile("Tel: +966 11 340 6686"), None);
    }

    #[test]
    fn the_character_list_comes_from_inference_yml() {
        let doc = YamlLoader::load_from_str("Global:\n  model_name: x\nPostProcess:\n  character_dict:\n  - '0'\n  - a\n  - ''''\n  - \\\n  - ب\n")
            .unwrap()
            .remove(0);
        assert_eq!(character_list(&doc).unwrap(), ["0", "a", "'", "\\", "ب"]);
        assert!(character_list(&YamlLoader::load_from_str("a: 1").unwrap().remove(0)).is_err());
    }

    #[test]
    fn settings_name_what_is_missing_and_load_fails_cleanly() {
        let err = Settings::from_lookup(|k| (k == "CARD_OCR_MODELS").then(|| "m".into())).unwrap_err();
        assert!(err.contains("ORT_DYLIB_PATH") && !err.contains("CARD_OCR_MODELS"), "{err}");
        let s = Settings { models: "no-such-folder".into(), runtime: "no-such-file.so".into() };
        assert!(Reader::load(&s).err().unwrap().contains("ORT_DYLIB_PATH"));
    }
}
