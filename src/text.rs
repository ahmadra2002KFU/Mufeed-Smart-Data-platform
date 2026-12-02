//! Text helpers: Arabic normalisation for matching and search, mobile and email clean-up.

/// Normalises text for comparison and search (never for storage):
/// lower case, no diacritics or tatweel, unified alef/yaa/taa marbuta/hamza forms,
/// Arabic-Indic digits to 0-9, punctuation to spaces, single spaces.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        // Invisible direction marks and joiners carry no meaning for matching.
        if matches!(ch, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
        {
            continue;
        }
        // Harakat, superscript alef and tatweel.
        if matches!(ch, '\u{064B}'..='\u{065F}' | '\u{0670}' | '\u{0640}') {
            continue;
        }
        let ch = match ch {
            'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
            'ى' | 'ئ' => 'ي',
            'ة' => 'ه',
            'ؤ' => 'و',
            _ => ascii_digit(ch).unwrap_or(ch),
        };
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    out
}

/// Search tokens: normalised words. Number tokens lose leading zeros so that "0501234567"
/// matches the stored "966501234567".
pub fn search_tokens(q: &str) -> Vec<String> {
    normalize(q)
        .split(' ')
        .filter(|t| !t.is_empty())
        .map(|t| {
            if t.chars().all(|c| c.is_ascii_digit()) {
                let trimmed = t.trim_start_matches('0');
                if trimmed.is_empty() { "0".to_string() } else { trimmed.to_string() }
            } else {
                t.to_string()
            }
        })
        .collect()
}

fn ascii_digit(ch: char) -> Option<char> {
    match ch {
        '\u{0660}'..='\u{0669}' => char::from_digit(ch as u32 - 0x0660, 10),
        '\u{06F0}'..='\u{06F9}' => char::from_digit(ch as u32 - 0x06F0, 10),
        _ => None,
    }
}

/// Trims and collapses inner whitespace. Used for every free-text field before storage.
pub fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// True when the text contains at least one Arabic letter.
pub fn has_arabic(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\u{0600}'..='\u{06FF}'))
}

/// Mobile number to stored form: digits only; Saudi mobiles as 9665XXXXXXXX.
/// Other international numbers are kept as 8-15 digits (country code first).
pub fn mobile(raw: &str) -> Result<String, String> {
    let invalid = || format!("رقم الجوال «{raw}» غير صحيح (مثال صحيح: 0501234567)");
    if raw.chars().any(|c| c.is_alphabetic()) {
        return Err(invalid());
    }
    let digits: String = raw
        .chars()
        .filter_map(|c| ascii_digit(c).or(Some(c)))
        .filter(|c| c.is_ascii_digit())
        .collect();
    let digits = digits.strip_prefix("00").unwrap_or(&digits).to_string();
    let n = if digits.len() == 10 && digits.starts_with("05") {
        format!("966{}", &digits[1..])
    } else if digits.len() == 9 && digits.starts_with('5') {
        format!("966{digits}")
    } else {
        digits
    };
    if n.starts_with("966") {
        if n.len() == 12 && n.starts_with("9665") { Ok(n) } else { Err(invalid()) }
    } else if (8..=15).contains(&n.len()) && !n.starts_with('0') {
        Ok(n)
    } else {
        Err(invalid())
    }
}

/// Stored mobile to the local form people read: 9665XXXXXXXX -> 05XXXXXXXX, others as +digits.
pub fn display_mobile(stored: &str) -> String {
    match stored.strip_prefix("966") {
        Some(rest) if stored.len() == 12 => format!("0{rest}"),
        _ if stored.is_empty() => String::new(),
        _ => format!("+{stored}"),
    }
}

/// Email to stored form (trimmed, lower case) after a basic shape check.
pub fn email(raw: &str) -> Result<String, String> {
    let e = raw.trim().to_lowercase();
    let ok = match e.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !domain.contains('@')
                && !e.contains(char::is_whitespace)
        }
        None => false,
    };
    if ok { Ok(e) } else { Err(format!("البريد «{raw}» غير صحيح")) }
}

/// Entity aliases are stored as one text; separators: comma, Arabic comma, semicolon, new line.
pub fn split_aliases(s: &str) -> impl Iterator<Item = &str> {
    s.split([',', '،', ';', '؛', '\n']).map(str::trim).filter(|a| !a.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_arabic_forms() {
        assert_eq!(normalize("  وزارةُ  الطّاقة - الرياض "), "وزاره الطاقه الرياض");
        assert_eq!(normalize("إدارة"), normalize("اداره"));
        assert_eq!(normalize("مستشفى"), normalize("مستشفي"));
        assert_eq!(normalize("ABC Co."), "abc co");
        assert_eq!(normalize("٠٥٠١٢٣"), "050123");
    }

    #[test]
    fn mobile_forms() {
        assert_eq!(mobile("0501234567").unwrap(), "966501234567");
        assert_eq!(mobile("+966 50 123 4567").unwrap(), "966501234567");
        assert_eq!(mobile("00966501234567").unwrap(), "966501234567");
        assert_eq!(mobile("501234567").unwrap(), "966501234567");
        assert_eq!(mobile("٠٥٠١٢٣٤٥٦٧").unwrap(), "966501234567");
        assert_eq!(mobile("+971501234567").unwrap(), "971501234567");
        assert!(mobile("0112345678").is_err());
        assert!(mobile("96612345").is_err());
        assert!(mobile("abc").is_err());
        assert_eq!(display_mobile("966501234567"), "0501234567");
        assert_eq!(display_mobile("971501234567"), "+971501234567");
    }

    #[test]
    fn email_forms() {
        assert_eq!(email(" A.B@Example.com ").unwrap(), "a.b@example.com");
        assert!(email("a@b").is_err());
        assert!(email("no-at.com").is_err());
    }

    #[test]
    fn tokens() {
        assert_eq!(search_tokens("محمد 0501234567"), vec!["محمد", "501234567"]);
    }
}
