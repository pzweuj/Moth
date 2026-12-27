//! Sanitizing and URL rewriting for HTML embedded in classic MOBI conversion.
//! Active content (scripts, embedded objects) is removed before it is packaged.

use std::{collections::HashMap, sync::OnceLock};

use regex::Regex;

fn element_regex(name: &str) -> &'static Regex {
    static CACHE: OnceLock<HashMap<&'static str, Regex>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        ["script", "iframe", "object", "embed", "form"]
            .into_iter()
            .map(|name| {
                let pattern = format!(r"(?is)<{name}\b[^>]*>.*?</{name}\s*>");
                (name, Regex::new(&pattern).expect("element regex"))
            })
            .collect()
    });
    cache.get(name).expect("cached element regex")
}

fn strip_elements(html: &str, names: &[&str]) -> String {
    let mut out = html.to_owned();
    for name in names {
        out = element_regex(name).replace_all(&out, "").into_owned();
    }
    // Malformed chapters sometimes omit a closing tag. Remove any remaining
    // active-element tags as well; leaving their text is preferable to
    // allowing a browser to reinterpret the rest of the chapter as markup.
    static ACTIVE_TAGS: OnceLock<Regex> = OnceLock::new();
    out = ACTIVE_TAGS
        .get_or_init(|| {
            Regex::new(r"(?is)</?(?:script|iframe|object|embed|form)\b[^>]*>")
                .expect("active element tag regex")
        })
        .replace_all(&out, "")
        .into_owned();
    // `meta` and `base` are normally void elements, so the paired expression
    // above cannot match them. Neither is needed inside a reader chapter.
    static VOID_ELEMENTS: OnceLock<Regex> = OnceLock::new();
    VOID_ELEMENTS
        .get_or_init(|| Regex::new(r"(?is)<(?:meta|base)\b[^>]*?/?>").expect("void element regex"))
        .replace_all(&out, "")
        .into_owned()
}

fn strip_event_handlers(html: &str) -> String {
    static HANDLERS: OnceLock<Regex> = OnceLock::new();
    let re = HANDLERS.get_or_init(|| {
        Regex::new(r#"(?i)\s+on[a-z]+\s*=\s*("[^"]*"|'[^']*'|[^\s>]+)"#)
            .expect("event handler regex")
    });
    re.replace_all(html, "").into_owned()
}

/// Decode numeric (`&#106;`, `&#x6a;`) and common named HTML character
/// references so URL protocol checks cannot be bypassed via entity encoding.
fn decode_html_entities(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'&'
            && let Some((decoded, consumed)) = parse_html_entity(&value[index..])
        {
            output.push(decoded);
            index += consumed;
            continue;
        }
        let ch = value[index..].chars().next().unwrap_or_default();
        output.push(ch);
        index += ch.len_utf8();
    }
    output
}

fn parse_html_entity(tail: &str) -> Option<(char, usize)> {
    let bytes = tail.as_bytes();
    if bytes.first() != Some(&b'&') {
        return None;
    }
    if bytes.get(1) == Some(&b'#') {
        let mut cursor = 2;
        let (radix, start) = if matches!(bytes.get(cursor), Some(b'x' | b'X')) {
            cursor += 1;
            (16_u32, cursor)
        } else {
            (10_u32, cursor)
        };
        while cursor < bytes.len()
            && ((radix == 16 && bytes[cursor].is_ascii_hexdigit())
                || (radix == 10 && bytes[cursor].is_ascii_digit()))
        {
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        let digits = &tail[start..cursor];
        let consumed = if bytes.get(cursor) == Some(&b';') {
            cursor + 1
        } else {
            cursor
        };
        let code = u32::from_str_radix(digits.trim_start_matches('0'), radix)
            .ok()
            .or_else(|| digits.bytes().all(|b| b == b'0').then_some(0))?;
        let decoded = char::from_u32(code).unwrap_or('\u{FFFD}');
        return Some((decoded, consumed));
    }

    let mut cursor = 1;
    while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() {
        cursor += 1;
    }
    if cursor == 1 {
        return None;
    }
    let has_semi = bytes.get(cursor) == Some(&b';');
    let consumed = if has_semi { cursor + 1 } else { cursor };
    let name = tail[1..cursor].to_ascii_lowercase();
    let decoded = match name.as_str() {
        "colon" => ':',
        "tab" => '\t',
        "newline" => '\n',
        "amp" if has_semi => '&',
        "lt" if has_semi => '<',
        "gt" if has_semi => '>',
        "quot" if has_semi => '"',
        "apos" if has_semi => '\'',
        "nbsp" if has_semi => '\u{00A0}',
        _ => return None,
    };
    Some((decoded, consumed))
}

/// Allowlist check for URLs embedded in MOBI/EPUB HTML attributes.
///
/// Decodes HTML entities, strips whitespace and control characters, and allows
/// only relative paths, `#` fragment anchors, and `http:` / `https:` /
/// `mailto:` schemes.
pub fn is_safe_url(value: &str) -> bool {
    let decoded = decode_html_entities(value);
    let normalized = decoded
        .chars()
        .filter(|character| !character.is_whitespace() && !character.is_control())
        .collect::<String>()
        .to_ascii_lowercase();
    if normalized.is_empty() || normalized.starts_with('#') {
        return true;
    }
    if normalized.starts_with("//") {
        return false;
    }
    match normalized.find([':', '/', '?', '#']) {
        Some(pos) if normalized.as_bytes()[pos] == b':' => {
            matches!(&normalized[..pos], "http" | "https" | "mailto")
        }
        _ => true,
    }
}

/// Validate a URL-bearing attribute value (including comma-separated `srcset`).
pub fn is_safe_url_attribute(attribute: &str, value: &str) -> bool {
    if attribute.eq_ignore_ascii_case("srcset") {
        value.split(',').all(|candidate| {
            let candidate = candidate.split_whitespace().next().unwrap_or_default();
            is_safe_url(candidate)
        })
    } else {
        is_safe_url(value)
    }
}

/// Remove active content and neutralize dangerous URLs before classic MOBI
/// HTML is placed in the generated EPUB. Resource URLs remain relative to the
/// generated archive; the conversion layer rewrites embedded `recindex`
/// references separately.
pub fn sanitize_html(html: &str) -> String {
    let stripped = strip_elements(html, &["script", "iframe", "object", "embed", "form"]);
    let stripped = strip_event_handlers(&stripped);

    static URL_ATTRIBUTE: OnceLock<Regex> = OnceLock::new();
    let re = URL_ATTRIBUTE.get_or_init(|| {
        Regex::new(r#"(?i)(src|href|xlink:href|action|formaction|poster|data|srcset)\s*=\s*("([^"]*)"|'([^']*)'|([^\s>]+))"#).expect("url attribute regex")
    });
    re.replace_all(&stripped, |caps: &regex::Captures<'_>| {
        let attribute = &caps[1];
        let value = caps
            .get(3)
            .map(|m| m.as_str())
            .or_else(|| caps.get(4).map(|m| m.as_str()))
            .or_else(|| caps.get(5).map(|m| m.as_str()))
            .unwrap_or_default();
        if !is_safe_url_attribute(attribute, value) {
            return format!("{attribute}=\"#\"");
        }
        caps[0].to_owned()
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_active_content() {
        let html = r#"<p onclick="evil()">x</p><script>alert(1)</script><iframe src="https://evil"></iframe>"#;
        let out = sanitize_html(html);
        assert!(!out.contains("<script"));
        assert!(!out.contains("<iframe"));
        assert!(!out.contains("onclick"));
        assert!(out.contains("<p>x</p>"));
    }

    #[test]
    fn neutralizes_dangerous_urls() {
        let html = "<a href=\"java\nscript:alert(1)\">x</a><img src=\"data:text/html,<script>x</script>\"><a href=\"file:///etc/passwd\">f</a>";
        let out = sanitize_html(html);
        assert!(!out.to_ascii_lowercase().contains("javascript:"));
        assert!(!out.to_ascii_lowercase().contains("data:text/html"));
        assert!(!out.to_ascii_lowercase().contains("file:"));
        assert_eq!(out.matches("href=\"#\"").count(), 2);
    }

    #[test]
    fn neutralizes_entity_encoded_and_disallowed_schemes() {
        let html = concat!(
            r#"<a href="&#106;avascript:alert(1)">dec</a>"#,
            r#"<a href="&#x6A;avascript&colon;alert(1)">hex</a>"#,
            r#"<a href="java&#x09;script:alert(1)">tab</a>"#,
            r#"<a href="&#0000106avascript:alert(1)">nosemi</a>"#,
            r#"<img src="data:image/svg+xml,<svg onload=alert(1)>">"#,
            r#"<a href="https://example.com/book">ok-https</a>"#,
            r#"<a href="chapter-2.xhtml#sec1">ok-rel</a>"#,
            r##"<a href="#top">ok-hash</a>"##,
        );
        let out = sanitize_html(html);
        assert!(!out.contains("alert(1)"));
        assert!(!out.contains("data:image/svg+xml"));
        assert!(out.contains(r#"href="https://example.com/book""#));
        assert!(out.contains(r#"href="chapter-2.xhtml#sec1""#));
        assert!(out.contains(r##"href="#top""##));
    }

    #[test]
    fn strips_forms_metadata_and_dangerous_srcsets() {
        let html = r#"<meta http-equiv="refresh" content="0;url=https://evil"><base href="https://evil/"><form action="https://evil"><input></form><img srcset="filesystem:secret 1x, ../ok.png 2x"><img src=javascript:alert(1)><svg><use xlink:href="javascript:alert(1)"/></svg>"#;
        let out = sanitize_html(html);
        assert!(!out.to_ascii_lowercase().contains("<meta"));
        assert!(!out.to_ascii_lowercase().contains("<base"));
        assert!(!out.to_ascii_lowercase().contains("<form"));
        assert!(!out.to_ascii_lowercase().contains("filesystem:"));
        assert!(!out.to_ascii_lowercase().contains("javascript:"));
    }
}
