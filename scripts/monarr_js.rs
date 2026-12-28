//! Standalone host tool for the UI bundle. These rules target Monarr's globe
//! IIFE, boot module and wasm-bindgen glue, not arbitrary JavaScript.
mod monarr_wasm;

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    env, fs,
    path::PathBuf,
};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Ident,
    Quoted,
    Template,
    Regex,
    Number,
    Op,
    Punc,
}

struct Token {
    kind: Kind,
    text: String,
    newline: bool,
}

fn ident_part(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '$')
}

fn glsl_punct(ch: char) -> bool {
    matches!(
        ch,
        '=' | '+'
            | '-'
            | '*'
            | '/'
            | '('
            | ')'
            | ','
            | ';'
            | '<'
            | '>'
            | '?'
            | ':'
            | '!'
            | '&'
            | '|'
            | '{'
            | '}'
    )
}

fn can_start_regex(prev: Option<&Token>) -> bool {
    let Some(prev) = prev else { return true };
    match prev.kind {
        Kind::Punc => !matches!(prev.text.as_str(), ")" | "]" | "}"),
        Kind::Op => !matches!(prev.text.as_str(), "++" | "--"),
        Kind::Ident => matches!(
            prev.text.as_str(),
            "return"
                | "throw"
                | "case"
                | "delete"
                | "void"
                | "typeof"
                | "in"
                | "instanceof"
                | "new"
                | "else"
                | "do"
                | "yield"
                | "await"
                | "of"
        ),
        _ => false,
    }
}

// Keep line breaks that could trigger automatic semicolon insertion.
fn keep_newline(prev: &Token, cur: &Token) -> bool {
    let p = prev.text.as_str();
    let c = cur.text.as_str();
    if matches!(p, "return" | "yield" | "break" | "continue" | "throw") {
        return true;
    }
    let incomplete = match prev.kind {
        Kind::Punc => "([,{;:?=+-*/%&|^~!<>.".contains(p),
        Kind::Op => !matches!(p, "++" | "--"),
        Kind::Ident => matches!(
            p,
            "else"
                | "do"
                | "case"
                | "in"
                | "of"
                | "instanceof"
                | "typeof"
                | "void"
                | "delete"
                | "new"
        ),
        _ => false,
    };
    let continues = match cur.kind {
        Kind::Punc if p == "}" => ")}],;:".contains(c),
        Kind::Punc => ")}],;:?.&|=<>+-*/%^".contains(c),
        Kind::Op => matches!(
            c,
            "&&" | "||" | "??" | "?." | "=>" | "===" | "!==" | "==" | "!=" | "<=" | ">="
        ),
        Kind::Ident => matches!(c, "else" | "catch" | "finally" | "instanceof" | "in"),
        _ => false,
    };
    !incomplete && !continues
}

fn push(out: &mut String, value: &str, newline: bool) {
    if newline {
        out.push('\n');
    } else if let (Some(last), Some(first)) = (out.chars().next_back(), value.chars().next()) {
        if (ident_part(last) && ident_part(first))
            || (matches!(last, '+' | '-') && first == last)
            || (last == '/' && matches!(first, '/' | '*'))
            || (last == '<' && matches!(first, '!' | '/' | '-'))
        {
            out.push(' ');
        }
    }
    out.push_str(value);
}

fn render(tokens: &[Token]) -> String {
    let mut out = String::new();
    for token in tokens {
        push(&mut out, &token.text, token.newline);
    }
    out
}

fn minify_glsl(source: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for line in source.lines() {
        let line = line.split("//").next().unwrap().trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(line);
            out.push('\n');
            pending_space = false;
            continue;
        }
        for ch in line.chars() {
            if ch.is_whitespace() {
                pending_space = true;
                continue;
            }
            if pending_space {
                if let Some(last) = out.chars().next_back() {
                    if last != '\n'
                        && ((ident_part(last) && ident_part(ch))
                            || (matches!(last, '+' | '-') && ch == last)
                            || (last == '/' && matches!(ch, '/' | '*'))
                            || (!glsl_punct(last) && !glsl_punct(ch)))
                    {
                        out.push(' ');
                    }
                }
                pending_space = false;
            }
            out.push(ch);
        }
        pending_space = true;
    }
    out.trim().to_owned()
}

const OPS: &[&str] = &[
    ">>>=", "&&=", "||=", "??=", "<<=", ">>=", "===", "!==", ">>>", "**=", "...", "=>", "++", "--",
    "&&", "||", "??", "?.", "**", "==", "!=", "<=", ">=", "<<", ">>", "+=", "-=", "*=", "/=", "%=",
    "&=", "|=", "^=",
];

type Parse<T> = Result<T, &'static str>;

struct Lexer<'a> {
    rest: &'a str,
    globe: bool,
}

impl Lexer<'_> {
    fn bump(&mut self) -> Parse<char> {
        let mut chars = self.rest.chars();
        let ch = chars.next().ok_or("unexpected end of JavaScript literal")?;
        self.rest = chars.as_str();
        Ok(ch)
    }

    fn literal(&mut self, quote: char) -> Parse<()> {
        let mut class = false;
        loop {
            match self.bump()? {
                '\\' => {
                    self.bump()?;
                }
                '[' if quote == '/' => class = true,
                ']' if quote == '/' => class = false,
                ch if ch == quote && !class => break,
                '\n' | '\r' => return Err("unterminated JavaScript literal"),
                _ => (),
            }
        }
        if quote == '/' {
            self.rest = self.rest.trim_start_matches(char::is_alphabetic);
        }
        Ok(())
    }

    fn template(&mut self, depth: usize) -> Parse<String> {
        let mut out = String::from("`");
        let mut interpolated = false;
        loop {
            let ch = self.bump()?;
            out.push(ch);
            match ch {
                '\\' => out.push(self.bump()?),
                '`' => break,
                '$' if self.rest.starts_with('{') => {
                    interpolated = true;
                    out.push(self.bump()?);
                    out.push_str(&render(&self.tokens(depth + 1)?));
                    out.push('}');
                }
                _ => (),
            }
        }
        if self.globe && !interpolated && out.starts_with("`#version 300 es") {
            out = format!("`{}`", minify_glsl(&out[1..out.len() - 1]));
        }
        Ok(out)
    }

    fn number(&mut self, first: char) {
        if first == '0' && self.rest.starts_with(['x', 'X', 'b', 'B', 'o', 'O']) {
            self.rest = self
                .rest
                .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
            return;
        }
        let digit = |c: char| c.is_ascii_digit() || c == '_';
        self.rest = self.rest.trim_start_matches(|c| digit(c) || c == '.');
        if let Some(exponent) = self.rest.strip_prefix(['e', 'E']) {
            self.rest = exponent
                .strip_prefix(['+', '-'])
                .unwrap_or(exponent)
                .trim_start_matches(digit);
        }
        self.rest = self.rest.strip_prefix('n').unwrap_or(self.rest);
    }

    // Template interpolations use the same lexer, so braces in comments,
    // regexes and nested strings cannot prematurely terminate an expression.
    fn tokens(&mut self, depth: usize) -> Parse<Vec<Token>> {
        if depth > 64 {
            return Err("JavaScript template nesting too deep");
        }
        let mut result = Vec::new();
        let mut newline = false;
        let mut braces = 0usize;
        while !self.rest.is_empty() {
            let start = self.rest;
            let ch = self.bump()?;
            let mut template = None;
            let kind = match ch {
                c if c.is_whitespace() => {
                    newline |= matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
                    continue;
                }
                '/' if self.rest.starts_with('/') => {
                    self.rest = self.rest.trim_start_matches(|c| {
                        !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
                    });
                    continue;
                }
                '/' if self.rest.starts_with('*') => {
                    let (body, rest) = self.rest[1..]
                        .split_once("*/")
                        .ok_or("unterminated JavaScript comment")?;
                    newline |= body.contains(['\n', '\r', '\u{2028}', '\u{2029}']);
                    self.rest = rest;
                    continue;
                }
                '\'' | '"' => {
                    self.literal(ch)?;
                    Kind::Quoted
                }
                '`' => {
                    template = Some(self.template(depth)?);
                    Kind::Template
                }
                '/' if can_start_regex(result.last()) => {
                    self.literal(ch)?;
                    Kind::Regex
                }
                c if c.is_ascii_digit()
                    || (c == '.' && self.rest.starts_with(|x: char| x.is_ascii_digit())) =>
                {
                    self.number(c);
                    Kind::Number
                }
                c if c.is_alphabetic() || matches!(c, '_' | '$') => {
                    self.rest = self.rest.trim_start_matches(ident_part);
                    Kind::Ident
                }
                '}' if depth > 0 && braces == 0 => return Ok(result),
                _ => {
                    if ch == '{' {
                        braces += 1;
                    } else if ch == '}' {
                        braces = braces.checked_sub(1).ok_or("unmatched JavaScript brace")?;
                    }
                    if let Some(op) = OPS.iter().find(|&&op| {
                        start.starts_with(op)
                            && !(op == "?."
                                && start.as_bytes().get(2).is_some_and(u8::is_ascii_digit))
                    }) {
                        self.rest = &start[op.len()..];
                        Kind::Op
                    } else {
                        Kind::Punc
                    }
                }
            };
            let text =
                template.unwrap_or_else(|| start[..start.len() - self.rest.len()].to_owned());
            let mut token = Token {
                kind,
                text,
                newline: false,
            };
            token.newline = newline && result.last().is_some_and(|prev| keep_newline(prev, &token));
            result.push(token);
            newline = false;
        }
        if depth > 0 || braces != 0 {
            return Err("unterminated JavaScript block or interpolation");
        }
        Ok(result)
    }
}

const RESERVED: &str = "
const let var function class return if else for while do switch case default break continue
try catch finally throw new delete typeof void in of instanceof this super true false null
undefined async await yield static get set extends import export from as NaN Infinity
arguments with eval window document Math Number String Boolean Array Object Map Set WeakMap
WeakSet Date RegExp Error TypeError RangeError Promise JSON URL URLSearchParams WebSocket
Float32Array Float64Array Uint8Array Uint16Array Uint32Array Int8Array Int16Array Int32Array
Uint8ClampedArray ArrayBuffer DataView TextDecoder TextEncoder Image ImageData
CanvasRenderingContext2D WebGL2RenderingContext ResizeObserver MutationObserver
IntersectionObserver AbortController Headers Request Response fetch localStorage
sessionStorage navigator location performance console requestAnimationFrame
cancelAnimationFrame setTimeout clearTimeout setInterval clearInterval encodeURIComponent
decodeURIComponent isFinite isNaN parseInt parseFloat devicePixelRatio getComputedStyle
matchMedia atob btoa structuredClone globalThis Symbol BigInt Proxy Reflect Intl crypto
HTMLElement Element Node Event CustomEvent DOMParser Path2D OffscreenCanvas Blob FileReader
WebAssembly FinalizationRegistry WeakRef ReadableStream ReadableStreamDefaultReader
ReadableStreamBYOBReader ReadableStreamBYOBRequest WritableStream TransformStream
ByteLengthQueuingStrategy CountQueuingStrategy queueMicrotask AbortSignal CSS";

fn short_names(private: bool) -> impl Iterator<Item = String> {
    const LETTERS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let (prefix, first) = if private { ("_", CHARS) } else { ("", LETTERS) };
    first.chars().map(move |x| format!("{prefix}{x}")).chain(
        first
            .chars()
            .flat_map(move |x| CHARS.chars().map(move |y| format!("{prefix}{x}{y}"))),
    )
}

fn at(tokens: &[Token], i: usize) -> &str {
    tokens.get(i).map_or("", |t| t.text.as_str())
}

fn collect_params<'a>(tokens: &'a [Token], open_paren: usize, declarations: &mut HashSet<&'a str>) {
    if at(tokens, open_paren) != "(" {
        return;
    }
    let mut depth = 0usize;
    let mut in_default = false;
    let mut expect_param = true;
    for token in &tokens[open_paren + 1..] {
        let text = token.text.as_str();
        match text {
            "(" | "[" | "{" => {
                depth += 1;
                if depth == 1 {
                    expect_param = false;
                }
            }
            ")" if depth == 0 => break,
            ")" | "]" | "}" => depth -= 1,
            "," if depth == 0 => {
                in_default = false;
                expect_param = true;
            }
            "=" if depth == 0 => {
                in_default = true;
                expect_param = false;
            }
            "..." if depth == 0 && !in_default => {}
            _ if depth == 0 && !in_default && expect_param && token.kind == Kind::Ident => {
                declarations.insert(text);
                expect_param = false;
            }
            _ if depth == 0 => {
                expect_param = false;
            }
            _ => {}
        }
    }
}

fn matching_close_paren(tokens: &[Token], open_paren: usize) -> Option<usize> {
    if at(tokens, open_paren) != "(" {
        return None;
    }
    let mut depth = 0usize;
    for (i, token) in tokens.iter().enumerate().skip(open_paren) {
        match token.text.as_str() {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn compute_stmt_block_closes(tokens: &[Token]) -> HashSet<usize> {
    #[derive(Copy, Clone, Eq, PartialEq)]
    enum Brace {
        Stmt,
        Class,
        Expr,
    }
    let mut stack: Vec<Brace> = Vec::new();
    let mut closes = HashSet::new();
    for (i, token) in tokens.iter().enumerate() {
        match token.text.as_str() {
            "{" => {
                let prev = if i > 0 { at(tokens, i - 1) } else { "" };
                let prev2 = if i >= 2 { at(tokens, i - 2) } else { "" };
                let kind = if matches!(prev, "else" | "try" | "finally") {
                    Brace::Stmt
                } else if (prev == "class")
                    || (i >= 2
                        && tokens[i - 1].kind == Kind::Ident
                        && matches!(prev2, "class" | "extends"))
                {
                    Brace::Class
                } else if prev == ")" {
                    if let Some(open) = matching_open_paren(tokens, i - 1) {
                        let before = if open > 0 { at(tokens, open - 1) } else { "" };
                        if matches!(before, "if" | "for" | "while" | "switch" | "catch") {
                            Brace::Stmt
                        } else if stack.last() == Some(&Brace::Class) {
                            Brace::Stmt
                        } else if open >= 2 && at(tokens, open - 2) == "function" {
                            let fn_idx = open - 2;
                            let fn_prev = if fn_idx > 0 {
                                at(tokens, fn_idx - 1)
                            } else {
                                ""
                            };
                            let stmt_fn = fn_idx == 0
                                || matches!(fn_prev, ";" | "{" | "}" | "export")
                                || (fn_prev == "async"
                                    && (fn_idx == 1
                                        || matches!(
                                            at(tokens, fn_idx - 2),
                                            ";" | "{" | "}" | "export"
                                        )));
                            if stmt_fn {
                                Brace::Stmt
                            } else {
                                Brace::Expr
                            }
                        } else {
                            Brace::Expr
                        }
                    } else {
                        Brace::Expr
                    }
                } else {
                    Brace::Expr
                };
                stack.push(kind);
            }
            "}" => {
                if let Some(kind) = stack.pop() {
                    if matches!(kind, Brace::Stmt | Brace::Class) {
                        closes.insert(i);
                    }
                }
            }
            _ => {}
        }
    }
    closes
}

fn can_drop_semicolon(tokens: &[Token], i: usize) -> bool {
    if at(tokens, i) != ";" || at(tokens, i + 1) != "}" || i == 0 {
        return false;
    }
    let prev = at(tokens, i - 1);
    if matches!(prev, "{" | ";" | ":" | "else" | "do") {
        return false;
    }
    if prev == ")" {
        return matching_open_paren(tokens, i - 1).is_some_and(|open| {
            open == 0 || !matches!(at(tokens, open - 1), "if" | "while" | "for" | "with")
        });
    }
    true
}

fn matching_open_paren(tokens: &[Token], close_paren: usize) -> Option<usize> {
    if at(tokens, close_paren) != ")" {
        return None;
    }
    let mut depth = 0usize;
    for i in (0..=close_paren).rev() {
        match tokens[i].text.as_str() {
            ")" => depth += 1,
            "(" => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn collect_var_list<'a>(tokens: &'a [Token], kw_idx: usize, declarations: &mut HashSet<&'a str>) {
    let mut depth = 0usize;
    let mut expect_name = true;
    for token in &tokens[kw_idx + 1..] {
        if depth == 0 && token.newline && !expect_name {
            break;
        }
        let text = token.text.as_str();
        match text {
            "(" | "[" | "{" => {
                depth += 1;
                if depth == 1 {
                    expect_name = false;
                }
            }
            ")" | "]" | "}" => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            ";" | "in" | "of" if depth == 0 => break,
            "," if depth == 0 => expect_name = true,
            _ if depth == 0 && expect_name && token.kind == Kind::Ident => {
                declarations.insert(text);
                expect_name = false;
            }
            _ if depth == 0 => expect_name = false,
            _ => {}
        }
    }
}

fn fold_bool<'a>(name: &'a str, prev: &str, next: &str) -> Option<&'a str> {
    if matches!(prev, "." | "?." | "as")
        || matches!(next, "." | "?." | "[" | "(" | "**" | "=" | "as")
        || (next == ":" && matches!(prev, "{" | ","))
    {
        return None;
    }
    match name {
        "true" => Some("!0"),
        "false" => Some("!1"),
        _ => None,
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Delim {
    Block,
    Object,
    Paren,
    Bracket,
}

struct ScopeAnalysis<'a> {
    reserved: HashSet<&'a str>,
    frequency: HashMap<&'a str, usize>,
    private: Vec<&'a str>,
    locals: Vec<&'a str>,
}

fn analyze_scope<'a>(
    tokens: &'a [Token],
    collect_private: bool,
    module_mode: bool,
) -> ScopeAnalysis<'a> {
    let mut reserved: HashSet<&'a str> = RESERVED.split_whitespace().collect();
    let mut strings = String::new();
    for token in tokens {
        match token.kind {
            Kind::Quoted => strings.push_str(&token.text),
            Kind::Template if token.text.contains("${") => {
                for word in token.text.split(|c| !ident_part(c)) {
                    if !word.is_empty() {
                        reserved.insert(word);
                    }
                }
            }
            _ => (),
        }
    }

    let mut frequency = HashMap::new();
    let mut private = Vec::new();
    let mut declarations = HashSet::new();
    let mut exposed = HashSet::new();
    let mut delimiters: Vec<Delim> = Vec::new();
    let mut export_import_brace_depth: Option<usize> = None;

    for (i, t) in tokens.iter().enumerate() {
        let text = t.text.as_str();
        let prev = if i > 0 { at(tokens, i - 1) } else { "" };
        let prev2 = if i >= 2 { at(tokens, i - 2) } else { "" };
        let next = at(tokens, i + 1);

        if t.kind == Kind::Punc {
            match text {
                "{" => {
                    if module_mode
                        && export_import_brace_depth.is_none()
                        && (matches!(prev, "export" | "import")
                            || (prev == ","
                                && i >= 3
                                && at(tokens, i - 3) == "import"
                                && tokens[i - 2].kind == Kind::Ident))
                    {
                        export_import_brace_depth = Some(delimiters.len());
                    }
                    let is_block = matches!(
                        prev,
                        ")" | "=>"
                            | "try"
                            | "else"
                            | "do"
                            | "finally"
                            | "static"
                            | "class"
                            | ";"
                            | "}"
                    ) || (i >= 2
                        && tokens[i - 1].kind == Kind::Ident
                        && matches!(prev2, "class" | "extends"))
                        || (prev == "{" && delimiters.last() == Some(&Delim::Block));
                    delimiters.push(if is_block {
                        Delim::Block
                    } else {
                        Delim::Object
                    });
                }
                "(" => delimiters.push(Delim::Paren),
                "[" => delimiters.push(Delim::Bracket),
                "}" => {
                    delimiters.pop();
                    if export_import_brace_depth == Some(delimiters.len()) {
                        export_import_brace_depth = None;
                    }
                }
                ")" | "]" => {
                    delimiters.pop();
                }
                _ => {}
            }
            continue;
        }

        if t.kind == Kind::Op && text == "=>" {
            if i > 0 {
                if tokens[i - 1].kind == Kind::Ident
                    && !(i >= 2 && matches!(at(tokens, i - 2), "." | "?."))
                {
                    declarations.insert(tokens[i - 1].text.as_str());
                } else if at(tokens, i - 1) == ")" {
                    if let Some(open) = matching_open_paren(tokens, i - 1) {
                        collect_params(tokens, open, &mut declarations);
                    }
                }
            }
            continue;
        }

        if t.kind != Kind::Ident {
            continue;
        }

        let name = text;
        let count = frequency.entry(name).or_insert(0usize);
        *count += 1;

        match name {
            "const" | "let" | "var" => {
                collect_var_list(tokens, i, &mut declarations);
            }
            "function" => {
                if next == "(" {
                    collect_params(tokens, i + 1, &mut declarations);
                } else if next == "*" {
                    if at(tokens, i + 2) == "(" {
                        collect_params(tokens, i + 2, &mut declarations);
                    } else if tokens.get(i + 2).is_some_and(|tk| tk.kind == Kind::Ident)
                        && at(tokens, i + 3) == "("
                    {
                        declarations.insert(at(tokens, i + 2));
                        collect_params(tokens, i + 3, &mut declarations);
                    }
                } else if tokens.get(i + 1).is_some_and(|tk| tk.kind == Kind::Ident)
                    && at(tokens, i + 2) == "("
                {
                    declarations.insert(next);
                    collect_params(tokens, i + 2, &mut declarations);
                }
            }
            "catch" if next == "(" => {
                collect_params(tokens, i + 1, &mut declarations);
            }
            _ => {}
        }

        if name.chars().count() < 2 || reserved.contains(name) {
            continue;
        }
        if collect_private && name.starts_with('_') {
            if *count == 1 && !name.starts_with("__") && !strings.contains(name) {
                private.push(name);
            }
            continue;
        }

        if matches!(prev, "const" | "let" | "var" | "function" | "class")
            && matches!(next, "=" | ";" | "," | "of" | "in" | "(" | "{" | "extends")
        {
            declarations.insert(name);
        }

        let in_object = delimiters.last() == Some(&Delim::Object);
        let is_method_def = next == "("
            && matches!(
                prev,
                "}" | "{" | ";" | "," | "async" | "static" | "get" | "set" | "*"
            )
            && matching_close_paren(tokens, i + 1)
                .is_some_and(|close| at(tokens, close + 1) == "{");
        if matches!(prev, "." | "?.")
            || (next == ":" && (matches!(prev, "{" | "," | ";" | "}") || t.newline))
            || (in_object && matches!(prev, "{" | ",") && matches!(next, "}" | "," | "="))
            || is_method_def
        {
            exposed.insert(name);
        }

        if module_mode {
            let prev3 = if i >= 3 { at(tokens, i - 3) } else { "" };
            if prev == "export"
                || prev2 == "export"
                || (prev3 == "export" && prev2 == "async" && prev == "function")
                || prev == "import"
                || (prev == "as" && prev2 == "*")
                || export_import_brace_depth.is_some()
                || name.starts_with("__WASM_")
            {
                exposed.insert(name);
            }
        }
    }

    // Keep first-appearance order for equally common fields. Locals are
    // ranked by potential savings with a lexical tie-break for stable hashes.
    private.sort_by_key(|name| Reverse(frequency[name]));
    let mut locals: Vec<_> = declarations
        .into_iter()
        .filter(|name| {
            name.chars().count() >= 2
                && !reserved.contains(name)
                && !exposed.contains(name)
                && !strings.contains(name)
                && !(collect_private && name.starts_with('_'))
        })
        .collect();
    locals.sort_by_key(|&name| {
        (
            Reverse(frequency[name] * name.chars().count().saturating_sub(1)),
            name,
        )
    });

    ScopeAnalysis {
        reserved,
        frequency,
        private,
        locals,
    }
}

const GLOBE_GLOBALS: &[&str] = &[
    "window",
    "String",
    "Number",
    "Float32Array",
    "Date",
    "JSON",
    "performance",
    "encodeURIComponent",
];

fn is_global_ref(token: &Token, prev: &str, next: &str) -> bool {
    token.kind == Kind::Ident
        && !matches!(
            prev,
            "." | "?." | "const" | "let" | "var" | "function" | "class" | "typeof"
        )
        && !(next == ":" && matches!(prev, "{" | ","))
        && !matches!(next, "=" | "++" | "--")
}

// The globe owns single-underscore fields. Preserve public properties,
// shorthand, string lookups and identifiers used in template expressions.
fn mangle_globe(tokens: &[Token]) -> Parse<String> {
    let header = ["(", "(", ")", "=>", "{", "'use strict'", ";"];
    if !tokens
        .iter()
        .map(|t| t.text.as_str())
        .take(header.len())
        .eq(header)
        || tokens
            .iter()
            .any(|t| matches!(t.text.as_str(), "eval" | "with"))
    {
        return Ok(render(tokens));
    }

    let analysis = analyze_scope(tokens, true, false);
    let available = |name: &String| {
        !analysis.frequency.contains_key(name.as_str())
            && !analysis.reserved.contains(name.as_str())
    };
    let mut fields = short_names(true).filter(available).peekable();
    let mut names = short_names(false).filter(available).peekable();
    let mut rename = HashMap::new();
    for key in analysis.private {
        if fields.peek().is_some_and(|a| a.len() < key.len()) {
            rename.insert(key, fields.next().ok_or("globe field aliases exhausted")?);
        }
    }

    let mut global_counts: HashMap<&str, usize> = HashMap::new();
    let mut clear_timeout_calls = 0usize;
    let mut shadowed_globals: HashSet<&str> = HashSet::new();
    for i in header.len()..tokens.len() {
        let prev = at(tokens, i - 1);
        let name = at(tokens, i);
        let next = at(tokens, i + 1);
        if tokens[i].kind != Kind::Ident {
            continue;
        }
        if matches!(prev, "const" | "let" | "var" | "function" | "class")
            || (next == "=" && !matches!(prev, "." | "?."))
        {
            shadowed_globals.insert(name);
            continue;
        }
        if !is_global_ref(&tokens[i], prev, next) {
            continue;
        }
        if GLOBE_GLOBALS.contains(&name) {
            *global_counts.entry(name).or_insert(0) += 1;
        } else if name == "clearTimeout" && next == "(" {
            clear_timeout_calls += 1;
        }
    }

    let doc = names.next().ok_or("globe aliases exhausted")?;
    let math = names.next().ok_or("globe aliases exhausted")?;
    let get = names.next().ok_or("globe aliases exhausted")?;
    let create = names.next().ok_or("globe aliases exhausted")?;

    let mut global_order: Vec<&str> = GLOBE_GLOBALS
        .iter()
        .copied()
        .filter(|g| !shadowed_globals.contains(g) && global_counts.get(g).copied().unwrap_or(0) > 1)
        .collect();
    global_order.sort_by_key(|&g| {
        let count = global_counts[g];
        (Reverse(count * g.len().saturating_sub(1)), g)
    });

    let mut global_aliases: HashMap<&str, String> = HashMap::new();
    let mut global_decls: Vec<String> = Vec::new();
    for g in global_order {
        let count = global_counts[g];
        if let Some(peek) = names.peek() {
            let a_len = peek.len();
            if a_len < g.len() && count * (g.len() - a_len) > a_len + g.len() + 2 {
                let alias = names.next().ok_or("globe aliases exhausted")?;
                global_decls.push(format!("{alias}={g}"));
                global_aliases.insert(g, alias);
            }
        }
    }

    let clear_timeout_alias = if !shadowed_globals.contains("clearTimeout")
        && clear_timeout_calls > 1
        && names.peek().is_some_and(|a| {
            let a_len = a.len();
            a_len < "clearTimeout".len() && clear_timeout_calls * (12 - a_len) > a_len + 20
        }) {
        let alias = names.next().ok_or("globe aliases exhausted")?;
        global_decls.push(format!("{alias}=x=>clearTimeout(x)"));
        Some(alias)
    } else {
        None
    };

    for key in analysis.locals {
        if names.peek().is_some_and(|a| a.len() < key.len()) {
            rename.insert(key, names.next().ok_or("globe aliases exhausted")?);
        }
    }

    let mut out = render(&tokens[..header.len()]);
    out.push_str(&format!(
        "const {doc}=document,{math}=Math,{get}=x=>{doc}.getElementById(x),{create}=x=>{doc}.createElement(x)"
    ));
    for decl in &global_decls {
        out.push(',');
        out.push_str(decl);
    }
    out.push(';');

    let stmt_closes = compute_stmt_block_closes(tokens);
    let mut i = header.len();
    while i < tokens.len() {
        if can_drop_semicolon(tokens, i) {
            i += 1;
            continue;
        }
        let prev = at(tokens, i - 1);
        let name = at(tokens, i);
        let next = at(tokens, i + 1);
        let nl = tokens[i].newline && !stmt_closes.contains(&(i - 1));
        let global = is_global_ref(&tokens[i], prev, next);
        let mut value = name;
        if global && name == "document" {
            value = &doc;
            if next == "." && at(tokens, i + 3) == "(" {
                let helper = match at(tokens, i + 2) {
                    "getElementById" => Some(&get),
                    "createElement" => Some(&create),
                    _ => None,
                };
                if let Some(helper) = helper {
                    push(&mut out, helper, nl);
                    out.push('(');
                    i += 4;
                    continue;
                }
            }
        } else if global && name == "Math" {
            value = &math;
        } else if global && name == "clearTimeout" && next == "(" {
            if let Some(ref ct) = clear_timeout_alias {
                value = ct;
            }
        } else if global {
            if let Some(mapped) = global_aliases.get(name) {
                value = mapped;
            } else if let Some(folded) = fold_bool(name, prev, next) {
                value = folded;
            } else if let Some(mapped) = rename.get(name) {
                value = mapped;
            }
        } else if tokens[i].kind == Kind::Ident {
            if let Some(folded) = fold_bool(name, prev, next) {
                value = folded;
            } else if let Some(mapped) = rename.get(name) {
                value = mapped;
            }
        }
        push(&mut out, value, nl);
        i += 1;
    }
    Ok(out)
}

fn mangle_module(tokens: &[Token]) -> Parse<String> {
    if tokens
        .iter()
        .any(|t| matches!(t.text.as_str(), "eval" | "with"))
    {
        return Ok(render(tokens));
    }

    let analysis = analyze_scope(tokens, false, true);
    let available = |name: &String| {
        !analysis.frequency.contains_key(name.as_str())
            && !analysis.reserved.contains(name.as_str())
    };
    let mut names = short_names(false).filter(available).peekable();
    let mut rename = HashMap::new();
    for key in analysis.locals {
        if names.peek().is_some_and(|a| a.len() < key.len()) {
            rename.insert(key, names.next().ok_or("module aliases exhausted")?);
        }
    }

    let stmt_closes = compute_stmt_block_closes(tokens);
    let mut out = String::new();
    for (i, token) in tokens.iter().enumerate() {
        if can_drop_semicolon(tokens, i) {
            continue;
        }
        let prev = if i > 0 { at(tokens, i - 1) } else { "" };
        let name = token.text.as_str();
        let next = at(tokens, i + 1);
        let nl = token.newline && !(i > 0 && stmt_closes.contains(&(i - 1)));
        let value = if token.kind == Kind::Ident {
            if let Some(folded) = fold_bool(name, prev, next) {
                folded
            } else if let Some(mapped) = rename.get(name) {
                mapped.as_str()
            } else {
                name
            }
        } else {
            name
        };
        push(&mut out, value, nl);
    }
    Ok(out)
}

fn parse(source: &str, globe: bool) -> Parse<Vec<Token>> {
    Lexer {
        rest: source,
        globe,
    }
    .tokens(0)
}

/// Promote only a fully checked staging directory. A native build may be
/// snapshotting the previous dist, even when it uses a different Cargo target.
fn publish(staged: &std::path::Path) -> std::io::Result<()> {
    use std::{io, time::SystemTime};

    let invalid = || io::Error::other("expected a staged UI under dist/.build.*");
    let live = staged.parent().ok_or_else(invalid)?;
    if !live.ends_with("dist")
        || !staged
            .file_name()
            .and_then(|v| v.to_str())
            .is_some_and(|s| s.starts_with(".build."))
        || !staged.join("monarr_boot.js").is_file()
    {
        return Err(invalid());
    }
    let mut lock = fs::File::options()
        .read(true)
        .write(true)
        .open(live.with_extension("files"))?;
    lock.lock()?;
    let mut files = String::new();
    io::Read::read_to_string(&mut lock, &mut files)?;
    let mut actual = fs::read_dir(staged)?
        .map(|entry| {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                return Err(invalid());
            }
            entry.file_name().into_string().map_err(|_| invalid())
        })
        .collect::<io::Result<Vec<_>>>()?;
    actual.sort();
    if actual.iter().map(String::as_str).ne(files.lines()) {
        return Err(io::Error::other("staged UI does not match dist.files"));
    }
    // A killed publisher releases the OS lock but leaves this marker. A new
    // successful publication clears it without any manual lock removal.
    let marker = live.join(".incomplete");
    fs::write(&marker, [])?;
    for file in actual {
        let path = live.join(&file);
        fs::rename(staged.join(file), &path)?;
        // A web build may have finished between staging and promotion.
        // Rename retains the old mtime, which would hide the change from Cargo.
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(SystemTime::now())?;
    }
    fs::remove_file(marker)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let (Some(globe), Some(dist), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: monarr-js GLOBE_JS DIST_DIR".into());
    };
    let dist = PathBuf::from(dist);
    if globe == "--publish" {
        return Ok(publish(&dist)?);
    }
    let js = dist.join("monarr_ui.js");
    let boot = dist.join("monarr_boot.js");
    let wasm = dist.join("monarr_ui_bg.wasm");
    if globe == "--split-functions" {
        let symbols = fs::read_to_string(dist.join("symbols"))?;
        let (admin_names, settings_names) =
            monarr_wasm::admin_and_settings_functions(&fs::read(wasm)?, &symbols)?;
        fs::write(dist.join("admin-functions"), admin_names.join("\n") + "\n")?;
        fs::write(
            dist.join("settings-functions"),
            settings_names.join("\n") + "\n",
        )?;
        return Ok(());
    }
    let globe = mangle_globe(&parse(&fs::read_to_string(globe)?, true)?)?;
    let boot_js = mangle_module(&parse(&fs::read_to_string(&boot)?, false)?)?;
    let globe_module = dist.join("monarr_globe.js");
    let globe_wasm = dist.join("monarr_globe_bg.wasm");
    let globe_glue = render(&parse(&fs::read_to_string(&globe_module)?, false)?);
    let mut globe_bytes = fs::read(&globe_wasm)?;
    monarr_wasm::repair_externref_table_export(&mut globe_bytes)?;
    let mut glue = parse(&fs::read_to_string(&js)?, false)?;
    let mut bytes = fs::read(&wasm)?;
    monarr_wasm::repair_externref_table_export(&mut bytes)?;
    monarr_wasm::remap(&mut bytes, &mut glue)?;
    let glue_js = mangle_module(&glue)?;

    fs::write(dist.join("globe.min.js"), globe)?;
    fs::write(boot, boot_js)?;
    fs::write(globe_module, globe_glue)?;
    fs::write(globe_wasm, globe_bytes)?;
    fs::write(js, glue_js)?;
    fs::write(wasm, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_requires_a_complete_set_before_replacing_assets() {
        let root = env::temp_dir().join(format!("monarr-ui-publish-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let live = root.join("dist");
        let staged = live.join(".build.test");
        fs::create_dir_all(&staged).unwrap();
        fs::write(
            root.join("dist.files"),
            "monarr_boot.js\nmonarr_ui_bg.wasm\n",
        )
        .unwrap();
        let boot = live.join("monarr_boot.js");
        let marker = live.join(".incomplete");
        fs::write(&boot, "old").unwrap();
        fs::write(staged.join("monarr_boot.js"), "new").unwrap();

        assert!(publish(&staged).is_err());
        assert_eq!(fs::read_to_string(&boot).unwrap(), "old");
        assert!(!marker.exists());

        // Simulate the marker left by a previous interrupted publication.
        fs::write(&marker, []).unwrap();
        fs::write(staged.join("monarr_ui_bg.wasm"), b"new wasm").unwrap();
        publish(&staged).unwrap();
        assert_eq!(fs::read_to_string(boot).unwrap(), "new");
        assert_eq!(
            fs::read(live.join("monarr_ui_bg.wasm")).unwrap(),
            b"new wasm"
        );
        assert!(!marker.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preserves_js_boundaries_and_nested_template_data() {
        let js = r#"function f() { return /* a
            */ +n; } const t = `café // ${ `${ /[}\/]/g.test("}") }` }`;
            a = n / 2 + +b; b = a ? .5 : 1e-3; // comment"#;
        let expected = r#"function f(){return
+n;}const t=`café // ${`${/[}\/]/g.test("}")}`}`;a=n/2+ +b;b=a?.5:1e-3;"#;
        assert_eq!(render(&parse(js, false).unwrap()), expected);
        for invalid in ["'quote", "/* comment", "`text${value`", "return /[/"] {
            assert!(parse(invalid, false).is_err());
        }
    }

    #[test]
    fn globe_preserves_public_names_and_only_compacts_static_shaders() {
        let js = r#"(() => { 'use strict';
            const publicKey = 1; const internalName = 2;
            const visible = 3;
            window.MonarrGlobe = {publicKey, label: `${visible}`, value: internalName};
            const shader = `#version 300 es
                // comment
                void main() { float rgb = 0.; }`;
        })();"#;
        let compact = mangle_globe(&parse(js, true).unwrap()).unwrap();
        assert!(compact.contains("window.MonarrGlobe={publicKey,label:`${visible}`,value:"));
        assert!(compact.contains("`#version 300 es\nvoid main(){float rgb=0.;}`"));
        assert!(!compact.contains("internalName"));
        let dynamic = parse("(()=>{'use strict';eval('document')})();", true).unwrap();
        assert_eq!(mangle_globe(&dynamic).unwrap(), render(&dynamic));
    }

    #[test]
    fn module_preserves_exports_methods_destructuring_and_placeholders_while_mangling_helpers() {
        let js = r#"
            import init from '/assets/monarr-ui.js?v=__WASM_JS_V__';
            export class Playback {
                static __wrap(ptr) { return ptr; }
                free() { return this.__wbg_ptr; }
            }
            export function keepExported(arg0, arg1) {
                const { instance, module } = arg0;
                const val = getStringFromWasm0(arg0, arg1);
                return { instance, module, val, url: '/assets/monarr-ui.wasm?v=__WASM_V__' };
            }
            function getStringFromWasm0(arg0, arg1) {
                let firstVal = arg0, secondVal = arg1;
                const fn2 = (alphaParam, betaParam) => alphaParam + betaParam;
                try { return fn2(firstVal, secondVal); } catch (caughtErr) { return caughtErr; }
            }
            function initSync(module) { return module; }
            async function __wbg_init(module_or_path) { return init(module_or_path); }
            export { initSync, __wbg_init as default };
        "#;
        let compact = mangle_module(&parse(js, false).unwrap()).unwrap();
        assert!(compact.contains("export class Playback{static __wrap("));
        assert!(compact.contains("free(){return this.__wbg_ptr}"));
        assert!(compact.contains("export function keepExported("));
        assert!(compact.contains("const{instance,module}="));
        assert!(compact
            .contains("return{instance,module,val,url:'/assets/monarr-ui.wasm?v=__WASM_V__'}"));
        assert!(compact.contains("'/assets/monarr-ui.js?v=__WASM_JS_V__'"));
        assert!(compact.contains("export{initSync,__wbg_init as default};"));
        assert!(!compact.contains("getStringFromWasm0"));
        assert!(!compact.contains("alphaParam"));
        assert!(!compact.contains("betaParam"));
        assert!(!compact.contains("caughtErr"));
        assert!(!compact.contains("firstVal"));
        assert!(!compact.contains("secondVal"));

        let stmt_call = r#"
            function getDataViewMemory0() { return {}; }
            export function useIt(x) {
                if (x) { getDataViewMemory0().setInt32(0, 1); }
                const objLit = { a: 1 }
                const arrFn = () => { return objLit }
                return arrFn()
            }
            export function emptyIf(x) { if (x) ; }
        "#;
        let stmt_compact = mangle_module(&parse(stmt_call, false).unwrap()).unwrap();
        assert!(!stmt_compact.contains("getDataViewMemory0"));
        assert!(stmt_compact.contains("if(x);}"));
        assert!(stmt_compact.contains(".setInt32(0,1)}const "));
        assert!(stmt_compact.contains("{a:1}\nconst "));
        assert!(stmt_compact.contains("}\nreturn "));
    }

    #[test]
    fn boolean_folding_avoids_keys_member_access_exponent_and_html_comment_open() {
        let js = r#"
            const obj = { true: 1, false: 2 };
            const s = true.toString();
            const p = false ** 2;
            const m = obj.true;
            const flag = a < true ? true : false;
        "#;
        let compact = mangle_module(&parse(js, false).unwrap()).unwrap();
        assert!(compact.contains("{true:1,false:2}"));
        assert!(compact.contains("true.toString()"));
        assert!(compact.contains("false**2"));
        assert!(compact.contains(".true;"));
        assert!(compact.contains("a< !0?!0:!1;"));
    }

    #[test]
    fn globe_aliases_beneficial_globals_safely_and_preserves_properties_and_typeof() {
        let js = r#"(() => { 'use strict';
            const a1 = window.devicePixelRatio + window.innerWidth + window.innerHeight;
            window.MonarrGlobe = { String: 1, Date: 2, ref: obj.window };
            const s = String(a1) + String(1) + String(2) + String(3);
            const n = Number(s) + Number(1) + Number(2) + Number(3);
            const f = new Float32Array(4); const f2 = new Float32Array(8); const f3 = new Float32Array(16);
            const t = Date.now() + Date.now() + Date.now() + Date.now() + Date.now();
            const j = JSON.stringify(f) + JSON.stringify(f2) + JSON.stringify(f3) + JSON.stringify(t) + JSON.stringify(n);
            const p = performance.now() + performance.now() + performance.now();
            const u = encodeURIComponent(s) + encodeURIComponent(j);
            clearTimeout(1); clearTimeout(2); clearTimeout(3);
            if (typeof window !== 'undefined') return [a1, s, n, f, f2, f3, t, j, p, u];
        })();"#;
        let compact = mangle_globe(&parse(js, true).unwrap()).unwrap();
        assert!(compact.contains("=window"));
        assert!(compact.contains("=String"));
        assert!(compact.contains("=Number"));
        assert!(compact.contains("=Float32Array"));
        assert!(compact.contains("=Date"));
        assert!(compact.contains("=JSON"));
        assert!(compact.contains("=performance"));
        assert!(compact.contains("=encodeURIComponent"));
        assert!(compact.contains("=x=>clearTimeout(x)"));
        assert!(compact.contains(".MonarrGlobe={String:1,Date:2,ref:obj.window}"));
        assert!(compact.contains("typeof window!=='undefined'"));
        assert_eq!(compact.matches("Float32Array").count(), 1);
        assert_eq!(compact.matches("encodeURIComponent").count(), 1);
        assert_eq!(compact.matches("clearTimeout").count(), 1);
    }
}
