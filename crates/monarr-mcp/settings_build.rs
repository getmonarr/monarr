//! Derive the MCP settings inventory from the same Rust structs the daemon loads.
//! An empty account list or absent optional section must not hide its settings.
use quote::ToTokens;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use syn::{punctuated::Punctuated, Attribute, Expr, Item, ItemEnum, ItemStruct, Lit, Meta, Token};

fn serde_attr(attrs: &[Attribute], key: &str) -> Option<String> {
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        let entries = attr
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .expect("valid serde attributes");
        for entry in entries {
            if entry.path().is_ident(key) {
                if let Meta::NameValue(kv) = entry {
                    if let Expr::Lit(expr) = kv.value {
                        if let Lit::Str(literal) = expr.lit {
                            return Some(literal.value());
                        }
                    }
                }
                return Some(String::new());
            }
        }
    }
    None
}

fn variants(item: &ItemEnum) -> Vec<String> {
    let case = serde_attr(&item.attrs, "rename_all");
    item.variants
        .iter()
        .map(|v| {
            let name = v.ident.to_string();
            serde_attr(&v.attrs, "rename").unwrap_or_else(|| match case.as_deref() {
                Some("snake_case") => {
                    let mut out = String::new();
                    for (i, c) in name.chars().enumerate() {
                        if i > 0 && c.is_ascii_uppercase() {
                            out.push('_');
                        }
                        out.push(c.to_ascii_lowercase());
                    }
                    out
                }
                Some("lowercase") => name.to_ascii_lowercase(),
                None => name,
                _ => panic!("unsupported enum naming in {}", item.ident),
            })
        })
        .collect()
}

#[derive(Default)]
struct Inventory {
    objects: BTreeMap<String, ItemStruct>,
    enums: BTreeMap<String, ItemEnum>,
}

impl Inventory {
    // Seed a single element of each object array and only required properties.
    // Serde supplies the real defaults for omitted fields when the tool loads.
    fn walk(&self, ty: &str, prefix: &str, fields: &mut Map<String, Value>) -> Value {
        let object = &self.objects[ty];
        let defaulted = serde_attr(&object.attrs, "default").is_some();
        let mut seed = Map::new();
        for field in &object.fields {
            let rust_type = field.ty.to_token_stream().to_string().replace(' ', "");
            if serde_attr(&field.attrs, "flatten").is_some() {
                let flat = self.walk(&rust_type, prefix, fields);
                seed.extend(flat.as_object().unwrap().clone());
                continue;
            }
            let name = serde_attr(&field.attrs, "rename")
                .unwrap_or_else(|| field.ident.as_ref().unwrap().to_string());
            let path = format!("{prefix}{name}");
            let optional = rust_type
                .strip_prefix("Option<")
                .and_then(|s| s.strip_suffix('>'));
            let raw = optional.unwrap_or(&rust_type);
            let vec_item = raw.strip_prefix("Vec<").and_then(|s| s.strip_suffix('>'));
            let map_item = raw
                .strip_prefix("BTreeMap<String,")
                .and_then(|s| s.strip_suffix('>'));
            let base = vec_item.or(map_item).unwrap_or(raw);
            let required =
                !defaulted && optional.is_none() && serde_attr(&field.attrs, "default").is_none();
            let mut entry = json!({
                "optional": optional.is_some(), "required": required, "rust_type": rust_type
            });
            if let Some(alias) = serde_attr(&field.attrs, "alias") {
                entry["alias"] = alias.into();
            }
            let (kind, sample) = match base {
                "bool" => ("boolean", json!(false)),
                "u8" | "u16" | "u32" | "u64" | "usize" | "i32" | "i64" => ("integer", json!(0)),
                "f32" | "f64" => ("number", json!(0)),
                "String" | "PathBuf" | "SecretString" => ("string", json!("")),
                "std::net::SocketAddr" => ("string", json!("127.0.0.1:0")),
                "chrono::DateTime<chrono::Utc>" => ("string", json!("1970-01-01T00:00:00Z")),
                _ if self.enums.contains_key(base) => {
                    let values = variants(&self.enums[base]);
                    entry["choices"] = json!(values);
                    ("string", json!(values[0]))
                }
                _ if self.objects.contains_key(base) => {
                    ("object", self.walk(base, &format!("{path}."), fields))
                }
                _ => panic!("unhandled config type {base} at {path}"),
            };
            let sample = if vec_item.is_some() {
                entry["type"] = "array".into();
                entry["items"] = kind.into();
                json!([sample])
            } else if map_item.is_some() {
                entry["type"] = "map".into();
                entry["values"] = kind.into();
                json!({})
            } else {
                entry["type"] = kind.into();
                sample
            };
            if required || kind == "object" {
                seed.insert(name, sample);
            }
            assert!(fields.insert(path, entry).is_none());
        }
        Value::Object(seed)
    }
}

pub fn generate() {
    let mut inventory = Inventory::default();
    for file in [
        "config.rs",
        "config/edge.rs",
        "config/transmission.rs",
        "qbit.rs",
        "types.rs",
    ] {
        let path = format!("../monarr-core/src/{file}");
        println!("cargo:rerun-if-changed={path}");
        let parsed = syn::parse_file(&std::fs::read_to_string(path).unwrap()).unwrap();
        for item in parsed.items {
            match item {
                Item::Struct(s) => {
                    inventory.objects.insert(s.ident.to_string(), s);
                }
                Item::Enum(e) => {
                    inventory.enums.insert(e.ident.to_string(), e);
                }
                _ => {}
            }
        }
    }
    let mut fields = Map::new();
    let seed = inventory.walk("MonarrConfig", "", &mut fields);
    let dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(
        dir.join("settings.json"),
        json!({"fields": fields, "seed": seed}).to_string(),
    )
    .unwrap();
}
