//! Text for the XML that Monarr writes (guides, feeds, NFO files).
//!
//! XML 1.0 has no way to write most control characters. One of them in a title from a
//! provider makes the whole document unreadable for the client, so they are dropped.

use std::borrow::Cow;

fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{FFFD}' | '\u{10000}'..)
}

/// Drop the characters an XML 1.0 document cannot contain, without escaping the rest.
pub fn strip_invalid_xml_chars(text: &str) -> Cow<'_, str> {
    if text.chars().all(is_xml_char) {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.chars().filter(|c| is_xml_char(*c)).collect())
    }
}

/// Escape text for an XML element or a quoted attribute.
pub fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars().filter(|c| is_xml_char(*c)) {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_escaped_and_holds_no_character_xml_forbids() {
        let raw = "A\u{0}\u{B}\u{1F}\u{FFFF} <b>&\"'\n\té日😀";
        assert_eq!(escape_xml(raw), "A &lt;b&gt;&amp;&quot;&apos;\n\té日😀");
        assert_eq!(strip_invalid_xml_chars(raw), "A <b>&\"'\n\té日😀");
        assert!(matches!(
            strip_invalid_xml_chars("plain"),
            Cow::Borrowed("plain")
        ));
    }
}
