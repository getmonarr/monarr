//! Host-side CSS bundler for build_ui_wasm.sh. Keeps quoted strings, URLs,
//! custom properties, and math function spacing intact while compacting
//! selector combinators (`>`, `+`, `~`).
use std::{env, fs, io};

#[derive(Copy, Clone, Eq, PartialEq)]
enum Block {
    AtWrapper,
    Decls,
}

fn minify(source: &str) -> String {
    let mut output = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut spaced = false;
    let mut paren_depth = 0usize;
    let mut url_paren_depth: Option<usize> = None;
    let mut bracket_depth = 0usize;
    let mut blocks: Vec<Block> = Vec::new();
    let mut at_rule = false;
    let mut at_name = String::new();
    let mut in_decl_value = false;

    while let Some(c) = chars.next() {
        let in_selector = paren_depth == 0 && bracket_depth == 0 && !in_decl_value;
        match c {
            '/' if chars.next_if_eq(&'*').is_some() => {
                while let Some(part) = chars.next() {
                    if part == '*' && chars.next_if_eq(&'/').is_some() {
                        break;
                    }
                }
                spaced = true;
                continue;
            }
            ' ' | '\t' | '\r' | '\n' | '\x0c' => {
                spaced = true;
                continue;
            }
            '{' | '}' | ';' | ',' => {
                if c == '}' && output.ends_with(';') {
                    output.pop();
                }
                if paren_depth == 0 && bracket_depth == 0 {
                    match c {
                        '{' => {
                            let is_wrapper = at_rule
                                && !matches!(
                                    at_name.as_str(),
                                    "font-face" | "page" | "property" | "counter-style"
                                );
                            blocks.push(if is_wrapper {
                                Block::AtWrapper
                            } else {
                                Block::Decls
                            });
                            at_rule = false;
                            at_name.clear();
                            in_decl_value = false;
                        }
                        '}' => {
                            blocks.pop();
                            at_rule = false;
                            at_name.clear();
                            in_decl_value = false;
                        }
                        ';' => {
                            at_rule = false;
                            at_name.clear();
                            in_decl_value = false;
                        }
                        _ => {}
                    }
                }
            }
            '>' | '+' | '~' if in_selector => {}
            '!' if in_decl_value && paren_depth == 0 => {}
            '0' if in_decl_value
                && url_paren_depth.is_none()
                && chars.peek() == Some(&'.')
                && (spaced
                    || output.is_empty()
                    || !output.ends_with(|ch: char| {
                        ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.'
                    })) =>
            {
                let mut look = chars.clone();
                let _ = look.next(); // '.'
                if look.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                    let after_open = output.ends_with('(');
                    if spaced
                        && !output.is_empty()
                        && !output.ends_with(['{', '}', ';', ',', ':'])
                        && !after_open
                    {
                        output.push(' ');
                    }
                    spaced = false;
                    continue;
                }
                let after_open = output.ends_with('(');
                if spaced
                    && !output.is_empty()
                    && !output.ends_with(['{', '}', ';', ',', ':'])
                    && !after_open
                {
                    output.push(' ');
                }
            }
            _ => {
                let after_open = output.ends_with('(') && matches!(c, '\'' | '"' | ':');
                let after_combinator = in_selector && output.ends_with(['>', '+', '~']);
                if spaced
                    && !output.is_empty()
                    && !output.ends_with(['{', '}', ';', ',', ':'])
                    && !after_open
                    && !after_combinator
                {
                    output.push(' ');
                }
            }
        }
        spaced = false;
        output.push(c);
        match c {
            '(' => {
                if url_paren_depth.is_none()
                    && output.len() >= 4
                    && output[..output.len() - 1]
                        .to_ascii_lowercase()
                        .ends_with("url")
                {
                    url_paren_depth = Some(paren_depth);
                }
                paren_depth += 1;
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                if url_paren_depth == Some(paren_depth) {
                    url_paren_depth = None;
                }
            }
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '@' if paren_depth == 0 && bracket_depth == 0 && !in_decl_value => {
                at_rule = true;
                at_name.clear();
            }
            ':' if paren_depth == 0
                && bracket_depth == 0
                && blocks.last() == Some(&Block::Decls) =>
            {
                in_decl_value = true;
            }
            '\'' | '"' => {
                while let Some(part) = chars.next() {
                    output.push(part);
                    if part == '\\' {
                        if let Some(escaped) = chars.next() {
                            output.push(escaped);
                        }
                    } else if part == c {
                        break;
                    }
                }
            }
            _ if at_rule
                && paren_depth == 0
                && bracket_depth == 0
                && (c.is_ascii_alphanumeric() || c == '-')
                && output
                    .as_bytes()
                    .get(output.len().saturating_sub(at_name.len() + 2))
                    == Some(&b'@') =>
            {
                at_name.push(c.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    output
}

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    if args.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected input stylesheet(s) and output path",
        ));
    }
    let dest = args.next_back().unwrap();
    let mut source = String::new();
    for (i, path) in args.enumerate() {
        if i != 0 {
            source.push('\n');
        }
        let css = fs::read_to_string(path)?;
        // Preserve universal newline handling even inside quoted strings.
        if css.contains('\r') {
            source.push_str(&css.replace("\r\n", "\n").replace('\r', "\n"));
        } else {
            source.push_str(&css);
        }
    }
    let css = minify(&source);
    fs::write(
        dest,
        css.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_quoted_comments_escapes_and_selector_spaces() {
        assert_eq!(
            minify(r#".a/**/.b :hover, .c { content: "λ\" /* keep */"; color: red; }"#),
            r#".a .b :hover,.c{content:"λ\" /* keep */";color:red}"#
        );
    }

    #[test]
    fn preserves_legacy_spacing_inside_functions() {
        assert_eq!(
            minify("a { x: url( 'a b' ); y: calc( 1 + 2 ); } /* unclosed"),
            "a{x:url('a b' );y:calc( 1 + 2 )}"
        );
    }

    #[test]
    fn strips_combinator_spaces_while_preserving_custom_properties_math_and_strings() {
        let css = r#"
            :root { --topbar-h: 56px; --accent-glow: 0 0 8px rgba(0, 0, 0, 0.5); }
            .nav > .item + .item ~ .tail :hover {
                top: calc(var(--topbar-h) + 6px);
                margin: 0 +1px;
                opacity: 0.75 !important;
                content: "a > b + c ~ d 0.5";
                background: url("foo + bar > baz.svg");
            }
            @media (max-width: 768px) {
                .epg-track-head > span:first-child:nth-last-child(n+10) ~ span:nth-child(even) {
                    z-index: calc(var(--z-drawer) + 2);
                }
            }
        "#;
        let out = minify(css);
        assert!(out.contains(":root{--topbar-h:56px;--accent-glow:0 0 8px rgba(0,0,0,.5)}"));
        assert!(out.contains(".nav>.item+.item~.tail :hover{"));
        assert!(out.contains("top:calc(var(--topbar-h) + 6px);"));
        assert!(out.contains("margin:0 +1px;"));
        assert!(out.contains("opacity:.75!important;"));
        assert!(out.contains(r#"content:"a > b + c ~ d 0.5";"#));
        assert!(out.contains(r#"background:url("foo + bar > baz.svg")"#));
        assert!(out.contains(
            "@media (max-width:768px){.epg-track-head>span:first-child:nth-last-child(n+10)~span:nth-child(even){z-index:calc(var(--z-drawer) + 2)}}"
        ));
    }
}
