//! Deterministic import-name shortening for the wasm-bindgen web target.
//! Import shortening only edits the import section. The packaging pass also
//! reads function lengths before splitting the on-demand views.

use super::{Kind, Token};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

type Result<T> = std::result::Result<T, &'static str>;
const GLUE: &str = "./monarr_ui_bg.js";

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self
            .0
            .split_at_checked(size)
            .ok_or("truncated WebAssembly module")?;
        self.0 = rest;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    // Unsigned LEB128, with at most four payload bits in the fifth byte.
    fn uint(&mut self) -> Result<usize> {
        let mut n = 0;
        for shift in (0..=28).step_by(7) {
            let byte = self.byte()?;
            if shift == 28 && byte > 0xf {
                break;
            }
            n |= usize::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(n);
            }
        }
        Err("invalid WebAssembly u32")
    }

    fn name(&mut self) -> Result<&'a str> {
        let len = self.uint()?;
        std::str::from_utf8(self.take(len)?).map_err(|_| "invalid WebAssembly import name")
    }

    // Consume only descriptors supported by the wasm32 UI target. Reject
    // unknown encodings instead of guessing the offset of the next name.
    fn descriptor_info(&mut self) -> Result<(u8, Option<u8>)> {
        let kind = self.byte()?;
        let mut table_elem = None;
        match kind {
            0 => {
                self.uint()?;
            }
            1 | 2 => {
                if kind == 1 {
                    let elem = self.byte()?;
                    if !matches!(elem, 0x70 | 0x6f) {
                        return Err("unsupported WebAssembly table type");
                    }
                    table_elem = Some(elem);
                }
                let limits = self.byte()?;
                if !matches!(limits, 0 | 1 | 3) {
                    return Err("unsupported WebAssembly limits");
                }
                self.uint()?;
                if limits & 1 != 0 {
                    self.uint()?;
                }
            }
            3 => {
                if !matches!(self.byte()?, 0x7b..=0x7f | 0x70 | 0x6f) || self.byte()? > 1 {
                    return Err("unsupported WebAssembly global type");
                }
            }
            4 if self.byte()? == 0 => {
                self.uint()?;
            }
            _ => return Err("unsupported WebAssembly import descriptor"),
        }
        Ok((kind, table_elem))
    }

    fn descriptor(&mut self) -> Result<u8> {
        Ok(self.descriptor_info()?.0)
    }
}

/// Rust 1.99 symbols add crate hashes and generic arguments, and bracket the
/// type of a method. Reduce them to the plain path that older compilers print.
/// Trait methods have no such path, as older compilers name them by the trait.
fn view_path(symbol: &str) -> Option<String> {
    let mut path = String::with_capacity(symbol.len());
    let (mut depth, mut last) = (0usize, ' ');
    for c in symbol.strip_prefix('<').unwrap_or(symbol).chars() {
        match c {
            '[' | '<' => depth += 1,
            // The arrow of a function type does not close an argument list.
            '>' if last == '-' => {}
            ']' | '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => path.push(c),
            _ => {}
        }
        last = c;
    }
    let view = path.strip_prefix("monarr_ui::views::")?;
    (!view.contains(" as ")).then(|| view.to_owned())
}

/// LTO can give a shared callback (e.g. a signal getter in My Requests)
/// the name of an identical admin closure. Splitting those leaves null table
/// entries on cold links. Only defer substantial view bodies. Use the final
/// binary lengths, as the optimizer can fold a large source view into a shim.
pub(super) fn admin_and_settings_functions<'a>(
    bytes: &[u8],
    symbols: &'a str,
) -> Result<(Vec<&'a str>, Vec<&'a str>)> {
    let mut module = Reader(bytes);
    if module.take(8)? != b"\0asm\x01\0\0\0" {
        return Err("invalid WebAssembly module");
    }
    let mut imports = 0;
    while !module.0.is_empty() {
        let section = module.byte()?;
        let len = module.uint()?;
        let mut payload = Reader(module.take(len)?);
        if section == 2 {
            for _ in 0..payload.uint()? {
                payload.name()?;
                payload.name()?;
                imports += usize::from(payload.descriptor()? == 0);
            }
        } else if section == 10 {
            let mut sizes = vec![0; imports];
            for _ in 0..payload.uint()? {
                let size = payload.uint()?;
                payload.take(size)?;
                sizes.push(size);
            }
            let mut admin_names = Vec::new();
            let mut settings_names = Vec::new();
            for line in symbols.lines() {
                let (index, name) = line.split_once(':').ok_or("invalid symbol map")?;
                let index: usize = index.parse().map_err(|_| "invalid function index")?;
                let size = *sizes.get(index).ok_or("symbol outside function table")?;
                if size < 512 {
                    continue;
                }
                let Some(view) = view_path(name) else {
                    continue;
                };
                // Matches both `{{closure}}` and `{closure#0}`.
                let is_closure = view.contains("::{closure") || view.contains("::{{closure");
                let mut parts = view.split("::");
                let module = parts.next();
                let item = parts.next();
                let is_settings_module = matches!(
                    module,
                    Some(
                        "settings_profiles"
                            | "settings_indexers"
                            | "settings_system"
                            | "transition"
                    )
                );
                let is_settings_closure = is_closure
                    && (module == Some("settings")
                        || (module == Some("settings_setup") && item == Some("setup_workspace")));
                let is_settings_deferred = module == Some("settings")
                    && !matches!(item, Some("open_vault" | "settings_view"));
                let is_settings_setup_deferred = module == Some("settings_setup")
                    && matches!(
                        item,
                        Some(
                            "render_readiness_section"
                                | "render_qbit_fleet_card"
                                | "render_qbit_test_result"
                                | "render_port_summary"
                                | "render_arr_app_card"
                                | "render_module_card"
                                | "build_ecosystem_groups"
                                | "save_qbit_vault_secret"
                                | "setup_workspace"
                        )
                    );
                if is_settings_module
                    || is_settings_closure
                    || is_settings_deferred
                    || is_settings_setup_deferred
                {
                    settings_names.push(name);
                    continue;
                }
                // Tier 2: allow non-closure helpers >= 512 B in strictly admin-private
                // modules gated by main.rs (wasm-split shims direct calls cleanly).
                let is_admin_module =
                    matches!(module, Some("ops" | "library" | "schedule" | "livetv"));
                // Pipeline waits for the admin module. Defer queue and admin
                // subviews with it, keeping activity_nav, inspection::*, and
                // its small preview helpers available to requester and library
                // routes on cold links.
                let is_pipeline_admin = module == Some("pipeline")
                    && !matches!(
                        item,
                        Some("activity_nav" | "inspection" | "transfer_ep" | "norm_pct")
                    );
                // Tier 1: qbit_drawers (only used by pipeline/settings_setup)
                // is already gated by main.rs; keep shell helpers primary.
                let is_admin_closure = is_closure && module == Some("qbit_drawers");
                if is_admin_module || is_pipeline_admin || is_admin_closure {
                    admin_names.push(name);
                }
            }
            return (!admin_names.is_empty() && !settings_names.is_empty())
                .then_some((admin_names, settings_names))
                .ok_or("no on-demand views found");
        }
    }
    Err("missing WebAssembly code section")
}

fn push_u32(value: usize, out: &mut Vec<u8>) -> Result<()> {
    let mut n = u32::try_from(value).map_err(|_| "WebAssembly size exceeds u32")?;
    loop {
        let mut byte = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            return Ok(());
        }
    }
}

fn prefix(name: &str) -> Option<&str> {
    let (stem, hash) = name.rsplit_once('_')?;
    let ident = stem.strip_prefix("__wbg_")?;
    (!ident.is_empty()
        && ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(stem)
}

fn is_reserved_word(name: &str) -> bool {
    matches!(
        name,
        "arguments"
            | "as"
            | "async"
            | "await"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "eval"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "from"
            | "function"
            | "get"
            | "if"
            | "implements"
            | "import"
            | "in"
            | "Infinity"
            | "instanceof"
            | "interface"
            | "let"
            | "NaN"
            | "new"
            | "null"
            | "of"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "set"
            | "static"
            | "super"
            | "switch"
            | "target"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "undefined"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
    )
}

fn is_prototype_key(name: &str) -> bool {
    matches!(
        name,
        "__proto__"
            | "prototype"
            | "constructor"
            | "toString"
            | "toLocaleString"
            | "valueOf"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
    )
}

fn is_valid_ident(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    let valid_first = first.is_ascii_alphabetic() || matches!(first, b'_' | b'$');
    let valid_rest = bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'));
    valid_first && valid_rest && !is_reserved_word(name) && !is_prototype_key(name)
}

struct ShortNames {
    len: usize,
    index: usize,
}

impl Default for ShortNames {
    fn default() -> Self {
        Self { len: 1, index: 0 }
    }
}

impl ShortNames {
    fn next_candidate(&mut self) -> String {
        const FIRST: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_$";
        const REST: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_$";
        loop {
            let total = FIRST.len() * REST.len().pow((self.len - 1) as u32);
            if self.index < total {
                let mut n = self.index;
                self.index += 1;
                let mut buf = vec![0u8; self.len];
                for pos in (1..self.len).rev() {
                    buf[pos] = REST[n % REST.len()];
                    n /= REST.len();
                }
                buf[0] = FIRST[n];
                return String::from_utf8(buf).expect("ASCII identifier");
            }
            self.len += 1;
            self.index = 0;
        }
    }

    fn next_available(&mut self, occupied: &HashSet<String>) -> String {
        loop {
            let candidate = self.next_candidate();
            if is_valid_ident(&candidate) && !occupied.contains(&candidate) {
                return candidate;
            }
        }
    }
}

enum ImportChunk {
    Raw(Range<usize>),
    Rename {
        prefix_range: Range<usize>,
        suffix_range: Range<usize>,
        key: usize,
    },
}

pub(super) fn repair_externref_table_export(bytes: &mut Vec<u8>) -> Result<()> {
    let mut module = Reader(bytes);
    if module.take(8)? != b"\0asm\x01\0\0\0" {
        return Err("expected a WebAssembly v1 module");
    }

    let mut table_elem_types: Vec<u8> = Vec::new();
    let mut seen_import = false;
    let mut seen_table = false;
    let mut export_section: Option<(usize, usize, usize)> = None;

    while !module.0.is_empty() {
        let section = module.byte()?;
        let len_start = bytes.len() - module.0.len();
        let len = module.uint()?;
        let payload_start = bytes.len() - module.0.len();
        let payload = module.take(len)?;
        let payload_end = bytes.len() - module.0.len();

        match section {
            2 => {
                if seen_import {
                    return Err("duplicate WebAssembly import section");
                }
                seen_import = true;
                let mut imports = Reader(payload);
                let count = imports.uint()?;
                for _ in 0..count {
                    let _owner = imports.name()?;
                    let _name = imports.name()?;
                    let (kind, table_elem) = imports.descriptor_info()?;
                    if kind == 1 {
                        if let Some(elem_type) = table_elem {
                            table_elem_types.push(elem_type);
                        }
                    }
                }
                if !imports.0.is_empty() {
                    return Err("trailing bytes in WebAssembly import section");
                }
            }
            4 => {
                if seen_table {
                    return Err("duplicate WebAssembly table section");
                }
                seen_table = true;
                let mut tables = Reader(payload);
                let count = tables.uint()?;
                for _ in 0..count {
                    let elem_type = tables.byte()?;
                    if !matches!(elem_type, 0x70 | 0x6f) {
                        return Err("unsupported WebAssembly table type");
                    }
                    let limits = tables.byte()?;
                    if !matches!(limits, 0 | 1 | 3) {
                        return Err("unsupported WebAssembly limits");
                    }
                    tables.uint()?;
                    if limits & 1 != 0 {
                        tables.uint()?;
                    }
                    table_elem_types.push(elem_type);
                }
                if !tables.0.is_empty() {
                    return Err("trailing bytes in WebAssembly table section");
                }
            }
            7 => {
                if export_section.is_some() {
                    return Err("duplicate WebAssembly export section");
                }
                export_section = Some((len_start, payload_start, payload_end));
            }
            _ => {}
        }
    }

    let Some((len_start, payload_start, payload_end)) = export_section else {
        return Ok(());
    };
    let payload = &bytes[payload_start..payload_end];
    let mut exports = Reader(payload);
    let count = exports.uint()?;
    let count_len = payload.len() - exports.0.len();

    let mut new_payload = Vec::with_capacity(payload.len());
    new_payload.extend_from_slice(&payload[..count_len]);
    let mut changed = false;

    for _ in 0..count {
        let entry_start = payload.len() - exports.0.len();
        let export_name = exports.name()?;
        let kind = exports.byte()?;
        let idx_start = payload.len() - exports.0.len();
        let idx = exports.uint()?;
        let entry_end = payload.len() - exports.0.len();

        if export_name == "__wbindgen_externrefs" {
            if kind != 1 {
                return Err("__wbindgen_externrefs export is not a WebAssembly table");
            }
            match table_elem_types.get(idx) {
                Some(&0x6f) => {
                    new_payload.extend_from_slice(&payload[entry_start..entry_end]);
                }
                Some(&0x70) => {
                    let mut externref_indices = table_elem_types
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &elem)| (elem == 0x6f).then_some(i));
                    let Some(correct_idx) = externref_indices.next() else {
                        return Err(
                            "missing or ambiguous externref table for __wbindgen_externrefs",
                        );
                    };
                    if externref_indices.next().is_some() {
                        return Err(
                            "missing or ambiguous externref table for __wbindgen_externrefs",
                        );
                    }
                    new_payload.extend_from_slice(&payload[entry_start..idx_start]);
                    push_u32(correct_idx, &mut new_payload)?;
                    changed = true;
                }
                _ => return Err("invalid __wbindgen_externrefs table index"),
            }
        } else {
            new_payload.extend_from_slice(&payload[entry_start..entry_end]);
        }
    }

    if !exports.0.is_empty() {
        return Err("trailing bytes in WebAssembly export section");
    }
    if !changed {
        return Ok(());
    }

    let mut new_section_len = Vec::with_capacity(5);
    push_u32(new_payload.len(), &mut new_section_len)?;
    let mut out = Vec::with_capacity(
        len_start + new_section_len.len() + new_payload.len() + (bytes.len() - payload_end),
    );
    out.extend_from_slice(&bytes[..len_start]);
    out.extend_from_slice(&new_section_len);
    out.extend_from_slice(&new_payload);
    out.extend_from_slice(&bytes[payload_end..]);
    *bytes = out;
    Ok(())
}

pub(super) fn remap(bytes: &mut Vec<u8>, glue: &mut [Token]) -> Result<()> {
    let mut module = Reader(bytes);
    if module.take(8)? != b"\0asm\x01\0\0\0" {
        return Err("expected a WebAssembly v1 module");
    }
    let mut occupied: HashSet<String> = glue
        .iter()
        .map(|t| t.text.trim_matches(['\'', '"']).to_owned())
        .collect();
    let mut keys = HashMap::new();
    for (i, tokens) in glue.windows(3).enumerate() {
        let key = &tokens[1];
        if key.kind == Kind::Ident
            && prefix(&key.text).is_some()
            && matches!(tokens[0].text.as_str(), "{" | ",")
            && tokens[2].text == ":"
            && keys.insert(key.text.as_str(), i + 1).is_some()
        {
            return Err("duplicate wasm-bindgen glue key");
        }
    }

    let mut import_section: Option<(usize, usize, usize, usize, Vec<ImportChunk>, usize)> = None;
    let mut seen = HashSet::new();
    while !module.0.is_empty() {
        let section = module.byte()?;
        let len_start = bytes.len() - module.0.len();
        let len = module.uint()?;
        let payload_start = bytes.len() - module.0.len();
        let payload = module.take(len)?;
        let payload_end = bytes.len() - module.0.len();
        if section != 2 {
            continue;
        }
        if import_section.is_some() {
            return Err("duplicate WebAssembly import section");
        }
        let mut imports = Reader(payload);
        let count = imports.uint()?;
        let count_len = payload.len() - imports.0.len();
        let mut chunks = Vec::with_capacity(count);
        let mut rename_count = 0usize;
        for _ in 0..count {
            let entry_start = payload.len() - imports.0.len();
            let owner = imports.name()?;
            let name_start = payload.len() - imports.0.len();
            let name = imports.name()?;
            let name_end = payload.len() - imports.0.len();
            let kind = imports.descriptor()?;
            let entry_end = payload.len() - imports.0.len();

            if owner == GLUE {
                occupied.insert(name.to_owned());
            }
            if kind != 0 || owner != GLUE || prefix(name).is_none() {
                chunks.push(ImportChunk::Raw(entry_start..entry_end));
                continue;
            }
            if !seen.insert(name.to_owned()) {
                return Err("duplicate wasm-bindgen function import");
            }
            let key = *keys.get(name).ok_or("missing wasm-bindgen glue key")?;
            chunks.push(ImportChunk::Rename {
                prefix_range: entry_start..name_start,
                suffix_range: name_end..entry_end,
                key,
            });
            rename_count += 1;
        }
        if !imports.0.is_empty() {
            return Err("trailing bytes in WebAssembly import section");
        }
        import_section = Some((
            len_start,
            payload_start,
            payload_end,
            count_len,
            chunks,
            rename_count,
        ));
    }

    let Some((len_start, payload_start, payload_end, count_len, chunks, rename_count)) =
        import_section
    else {
        return Ok(());
    };
    if rename_count == 0 {
        return Ok(());
    }

    // Build and validate the entire rewritten section before modifying either artifact.
    let mut new_payload = Vec::with_capacity(payload_end - payload_start);
    new_payload.extend_from_slice(&bytes[payload_start..payload_start + count_len]);
    let mut glue_edits = Vec::with_capacity(rename_count);
    let mut gen = ShortNames::default();
    for chunk in chunks {
        match chunk {
            ImportChunk::Raw(range) => {
                new_payload.extend_from_slice(
                    &bytes[payload_start + range.start..payload_start + range.end],
                );
            }
            ImportChunk::Rename {
                prefix_range,
                suffix_range,
                key,
            } => {
                let short = gen.next_available(&occupied);
                occupied.insert(short.clone());
                new_payload.extend_from_slice(
                    &bytes[payload_start + prefix_range.start..payload_start + prefix_range.end],
                );
                push_u32(short.len(), &mut new_payload)?;
                new_payload.extend_from_slice(short.as_bytes());
                new_payload.extend_from_slice(
                    &bytes[payload_start + suffix_range.start..payload_start + suffix_range.end],
                );
                glue_edits.push((key, short));
            }
        }
    }
    let mut new_section_len = Vec::with_capacity(5);
    push_u32(new_payload.len(), &mut new_section_len)?;

    let mut out = Vec::with_capacity(
        len_start + new_section_len.len() + new_payload.len() + (bytes.len() - payload_end),
    );
    out.extend_from_slice(&bytes[..len_start]);
    out.extend_from_slice(&new_section_len);
    out.extend_from_slice(&new_payload);
    out.extend_from_slice(&bytes[payload_end..]);
    *bytes = out;
    for (key, short) in glue_edits {
        glue[key].text = short;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse, render};

    const NAME: &str = "__wbg_call_deadbeefdeadbeef";
    const SHORT: &str = "a";

    fn encode_import_section(entries: &[(&str, &str, u8)]) -> Vec<u8> {
        let mut payload = Vec::new();
        push_u32(entries.len(), &mut payload).unwrap();
        for &(owner, field, kind) in entries {
            push_u32(owner.len(), &mut payload).unwrap();
            payload.extend_from_slice(owner.as_bytes());
            push_u32(field.len(), &mut payload).unwrap();
            payload.extend_from_slice(field.as_bytes());
            payload.push(kind);
            match kind {
                0 => payload.push(0),
                2 => {
                    payload.push(0);
                    payload.push(1);
                }
                _ => unreachable!("unsupported test descriptor"),
            }
        }
        let mut section = vec![2];
        push_u32(payload.len(), &mut section).unwrap();
        section.extend_from_slice(&payload);
        section
    }

    fn fixture_with_sections(entries: &[(&str, &str, u8)], trailing: &[u8]) -> Vec<u8> {
        let mut bytes = b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0".to_vec();
        // Keep a copy of the original names inside a custom section.
        let mut custom = Vec::new();
        push_u32(1, &mut custom).unwrap();
        push_u32(GLUE.len(), &mut custom).unwrap();
        custom.extend_from_slice(GLUE.as_bytes());
        push_u32(NAME.len(), &mut custom).unwrap();
        custom.extend_from_slice(NAME.as_bytes());
        custom.extend_from_slice(&[0, 0]);
        bytes.push(0);
        push_u32(custom.len(), &mut bytes).unwrap();
        bytes.extend_from_slice(&custom);

        bytes.extend_from_slice(&encode_import_section(entries));
        bytes.extend_from_slice(trailing);
        bytes
    }

    fn fixture(owner: &str, name: &str) -> Vec<u8> {
        fixture_with_sections(&[(owner, name, 0)], &[])
    }

    /// A module whose function bodies have the given sizes.
    fn fixture_with_bodies(sizes: &[usize]) -> Vec<u8> {
        let mut payload = Vec::new();
        push_u32(sizes.len(), &mut payload).unwrap();
        for &size in sizes {
            push_u32(size, &mut payload).unwrap();
            payload.resize(payload.len() + size, 0);
        }
        let mut section = vec![10];
        push_u32(payload.len(), &mut section).unwrap();
        section.extend_from_slice(&payload);
        fixture_with_sections(&[(GLUE, NAME, 0)], &section)
    }

    #[test]
    fn both_compiler_symbol_formats_defer_the_same_views() {
        // Rust 1.88 symbol, Rust 1.99 symbol, whether to defer it.
        let views = [
            (
                "monarr_ui::views::settings::settings_view::{{closure}}::h54a00af5b28f6719",
                "monarr_ui[e6d8fffdbb741fa2]::views::settings::settings_view::{closure#0}",
                true,
            ),
            (
                "monarr_ui::views::settings_setup::setup_workspace::{{closure}}::{{closure}}",
                "monarr_ui[e6d8]::views::settings_setup::setup_workspace::{closure#4}::{closure#0}",
                true,
            ),
            // Methods, including those of a generic type.
            (
                "monarr_ui::views::pipeline::grid::Queue::row",
                "<monarr_ui[e6d8]::views::pipeline::grid::Queue>::row",
                true,
            ),
            (
                "monarr_ui::views::ops::plex::Table<T>::draw",
                "<monarr_ui[e6d8]::views::ops::plex::Table<[u8; 4]>>::draw::<fn() -> bool>",
                true,
            ),
            (
                "monarr_ui::views::pipeline::inspection::Inspector::open",
                "<monarr_ui[e6d8]::views::pipeline::inspection::Inspector>::open",
                false,
            ),
            (
                "monarr_ui::views::pipeline::activity_nav",
                "monarr_ui[e6d8]::views::pipeline::activity_nav",
                false,
            ),
            // A helper stays put when only its argument is a closure.
            (
                "monarr_ui::views::qbit_drawers::shared",
                "monarr_ui[e6d8]::views::qbit_drawers::shared::<fn() -> u8, \
                 monarr_ui[e6d8]::views::ops::tab::{closure#1}>",
                false,
            ),
            (
                "core::ops::function::FnOnce::call_once{{vtable.shim}}",
                "<monarr_ui[e6d8]::views::ops::plex::tab::{closure#0} as \
                 core[37ee]::ops::function::FnOnce<()>>::call_once::{shim:vtable#0}",
                false,
            ),
            (
                "monarr_ui::views::overview::overview_view::{{closure}}",
                "monarr_ui[e6d8]::views::overview::overview_view::{closure#2}",
                false,
            ),
        ];
        // The import takes the first index. The last body is too small to defer.
        let small = views.len();
        let mut sizes = vec![512; small];
        sizes.push(511);
        let module = fixture_with_bodies(&sizes);
        for old in [true, false] {
            let symbol = |i: usize| if old { views[i].0 } else { views[i].1 };
            let mut map = format!("0:{NAME}\n{}:{}\n", small + 1, symbol(0));
            for i in 0..small {
                map += &format!("{}:{}\n", i + 1, symbol(i));
            }
            let (admin, settings) = admin_and_settings_functions(&module, &map).unwrap();
            let mut combined = admin.clone();
            combined.extend(&settings);
            let expected: Vec<_> = (0..small).filter(|&i| views[i].2).map(symbol).collect();
            for name in &expected {
                assert!(combined.contains(name), "missing deferred symbol {name}");
            }
            assert_eq!(combined.len(), expected.len());
            assert!(settings.contains(&symbol(0)));
            assert!(settings.contains(&symbol(1)));
            assert!(admin.contains(&symbol(2)));
            assert!(admin.contains(&symbol(3)));
        }
    }

    #[test]
    fn only_updates_the_glue_function_and_matching_import() {
        let mut bytes = fixture(GLUE, NAME);
        let mut js = parse(&format!("const x={{{NAME}:()=>'{NAME}:'}};"), false).unwrap();
        remap(&mut bytes, &mut js).unwrap();
        assert_eq!(bytes, fixture(GLUE, SHORT));
        assert_eq!(render(&js), format!("const x={{{SHORT}:()=>'{NAME}:'}};"));
        let mut other = fixture("unrelated", NAME);
        remap(&mut other, &mut js).unwrap();
        assert_eq!(other, fixture("unrelated", NAME));
    }

    #[test]
    fn failures_do_not_partially_rewrite_either_asset() {
        let valid = fixture(GLUE, NAME);
        let mut corrupt = valid.clone();
        // Invalid u32 follows a complete matching import.
        corrupt.extend([0, 0xff, 0xff, 0xff, 0xff, 0x10]);
        let mut duplicate_import_section = valid.clone();
        duplicate_import_section.extend_from_slice(&encode_import_section(&[(GLUE, NAME, 0)]));
        let duplicate_func = fixture_with_sections(&[(GLUE, NAME, 0), (GLUE, NAME, 0)], &[]);
        for (mut bytes, keys) in [
            (valid.clone(), "".to_owned()),
            (valid.clone(), format!("{NAME}:1,{NAME}:2")),
            (valid[..valid.len() - 1].to_vec(), format!("{NAME}:1")),
            (corrupt, format!("{NAME}:1")),
            (duplicate_import_section, format!("{NAME}:1")),
            (duplicate_func, format!("{NAME}:1")),
        ] {
            let before = bytes.clone();
            let source = format!("const x={{{keys}}};");
            let mut js = parse(&source, false).unwrap();
            assert!(remap(&mut bytes, &mut js).is_err());
            assert_eq!(bytes, before);
            assert_eq!(render(&js), source);
        }
    }

    #[test]
    fn avoids_collisions_reserved_words_and_prototype_keys() {
        assert!(!is_valid_ident(""));
        assert!(!is_valid_ident("1a"));
        for bad in [
            "if",
            "do",
            "in",
            "for",
            "class",
            "await",
            "__proto__",
            "constructor",
            "toString",
            "valueOf",
        ] {
            assert!(!is_valid_ident(bad), "{bad} should be rejected");
        }
        let mut bytes = fixture_with_sections(&[(GLUE, "c", 0), (GLUE, NAME, 0)], &[]);
        let mut js = parse(&format!("const x={{a:1,'b':2,{NAME}:()=>1}};"), false).unwrap();
        remap(&mut bytes, &mut js).unwrap();
        assert_eq!(
            bytes,
            fixture_with_sections(&[(GLUE, "c", 0), (GLUE, "d", 0)], &[])
        );
        assert_eq!(render(&js), "const x={a:1,'b':2,d:()=>1};");
    }

    #[test]
    fn reencodes_leb128_over_127_byte_boundary() {
        let long_name = format!("__wbg_{}_deadbeefdeadbeef", "x".repeat(110));
        assert!(long_name.len() > 127);
        let trailing = [0u8, 5, 1, b't', 1, 2, 3];
        let mut bytes =
            fixture_with_sections(&[(GLUE, &long_name, 0), (GLUE, "memory", 2)], &trailing);
        let mut js = parse(&format!("const x={{{long_name}:()=>1}};"), false).unwrap();
        remap(&mut bytes, &mut js).unwrap();
        assert_eq!(
            bytes,
            fixture_with_sections(&[(GLUE, "a", 0), (GLUE, "memory", 2)], &trailing)
        );
        assert_eq!(render(&js), "const x={a:()=>1};");
    }

    fn encode_table_section(elem_types: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        push_u32(elem_types.len(), &mut payload).unwrap();
        for &elem in elem_types {
            payload.push(elem);
            payload.push(0); // limits: min only
            push_u32(128, &mut payload).unwrap();
        }
        let mut section = vec![4];
        push_u32(payload.len(), &mut section).unwrap();
        section.extend_from_slice(&payload);
        section
    }

    fn encode_export_section(entries: &[(&str, u8, usize)]) -> Vec<u8> {
        let mut payload = Vec::new();
        push_u32(entries.len(), &mut payload).unwrap();
        for &(name, kind, idx) in entries {
            push_u32(name.len(), &mut payload).unwrap();
            payload.extend_from_slice(name.as_bytes());
            payload.push(kind);
            push_u32(idx, &mut payload).unwrap();
        }
        let mut section = vec![7];
        push_u32(payload.len(), &mut section).unwrap();
        section.extend_from_slice(&payload);
        section
    }

    fn module_with_tables_and_exports(
        imported_tables: &[u8],
        defined_tables: &[u8],
        exports: &[(&str, u8, usize)],
        trailing: &[u8],
    ) -> Vec<u8> {
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        if !imported_tables.is_empty() {
            let mut payload = Vec::new();
            push_u32(imported_tables.len(), &mut payload).unwrap();
            for (i, &elem) in imported_tables.iter().enumerate() {
                let name = format!("t{i}");
                push_u32(3, &mut payload).unwrap();
                payload.extend_from_slice(b"env");
                push_u32(name.len(), &mut payload).unwrap();
                payload.extend_from_slice(name.as_bytes());
                payload.push(1); // table import
                payload.push(elem);
                payload.push(0);
                push_u32(1, &mut payload).unwrap();
            }
            bytes.push(2);
            push_u32(payload.len(), &mut bytes).unwrap();
            bytes.extend_from_slice(&payload);
        }
        if !defined_tables.is_empty() {
            bytes.extend_from_slice(&encode_table_section(defined_tables));
        }
        bytes.extend_from_slice(&encode_export_section(exports));
        bytes.extend_from_slice(trailing);
        bytes
    }

    #[test]
    fn repairs_wasm_opt_108_corrupted_externref_table_export() {
        let trailing = [0u8, 4, 1, b'z', 9, 8];
        let mut corrupted = module_with_tables_and_exports(
            &[],
            &[0x70, 0x6f],
            &[
                ("memory", 2, 0),
                ("__wbindgen_externrefs", 1, 0),
                ("main", 0, 1),
            ],
            &trailing,
        );
        let expected = module_with_tables_and_exports(
            &[],
            &[0x70, 0x6f],
            &[
                ("memory", 2, 0),
                ("__wbindgen_externrefs", 1, 1),
                ("main", 0, 1),
            ],
            &trailing,
        );
        repair_externref_table_export(&mut corrupted).unwrap();
        assert_eq!(corrupted, expected);

        let mut imported_corrupted = module_with_tables_and_exports(
            &[0x70],
            &[0x6f],
            &[("__wbindgen_externrefs", 1, 0)],
            &trailing,
        );
        let imported_expected = module_with_tables_and_exports(
            &[0x70],
            &[0x6f],
            &[("__wbindgen_externrefs", 1, 1)],
            &trailing,
        );
        repair_externref_table_export(&mut imported_corrupted).unwrap();
        assert_eq!(imported_corrupted, imported_expected);
    }

    #[test]
    fn leaves_valid_externref_table_exports_byte_identical() {
        for (defined, idx) in [(&[0x70u8, 0x6f][..], 1usize), (&[0x6fu8][..], 0usize)] {
            let mut bytes = module_with_tables_and_exports(
                &[],
                defined,
                &[("__wbindgen_externrefs", 1, idx)],
                &[],
            );
            let before = bytes.clone();
            repair_externref_table_export(&mut bytes).unwrap();
            assert_eq!(bytes, before);
        }
    }

    #[test]
    fn fails_closed_on_invalid_or_ambiguous_externref_exports_without_mutating() {
        let cases = [
            module_with_tables_and_exports(
                &[],
                &[0x70, 0x6f],
                &[("__wbindgen_externrefs", 0, 1)],
                &[],
            ),
            module_with_tables_and_exports(
                &[],
                &[0x70, 0x6f],
                &[("__wbindgen_externrefs", 1, 2)],
                &[],
            ),
            module_with_tables_and_exports(&[], &[0x70], &[("__wbindgen_externrefs", 1, 0)], &[]),
            module_with_tables_and_exports(
                &[],
                &[0x70, 0x6f, 0x6f],
                &[("__wbindgen_externrefs", 1, 0)],
                &[],
            ),
        ];
        for mut bytes in cases {
            let before = bytes.clone();
            assert!(repair_externref_table_export(&mut bytes).is_err());
            assert_eq!(bytes, before);
        }
    }
}
