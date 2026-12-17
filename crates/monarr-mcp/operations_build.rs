//! Compile only reviewed, explicitly listed operations to typed control calls.
//! No HTTP redirects, reflection over arbitrary user input or string-to-URL routing.
use quote::{format_ident, quote, ToTokens};
use serde_json::json;
use std::{collections::BTreeMap, env, fs, path::PathBuf};
use syn::{FnArg, Item, Pat, TraitItem};

pub fn generate() {
    let src = "../monarr-kernel/src/control.rs";
    println!("cargo:rerun-if-changed={src}");
    println!("cargo:rerun-if-changed=operations.txt");
    println!("cargo:rerun-if-changed=workflows.json");
    println!("cargo:rerun-if-changed=operations_build.rs");
    let file = syn::parse_file(&fs::read_to_string(src).unwrap()).unwrap();
    let control = file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Trait(t) if t.ident == "ControlPlane" => Some(t),
            _ => None,
        })
        .unwrap();
    let mut methods = BTreeMap::new();
    for item in &control.items {
        if let TraitItem::Fn(method) = item {
            methods.insert(method.sig.ident.to_string(), &method.sig);
        }
    }
    let mut inventory = BTreeMap::new();
    let mut arms = Vec::new();
    for line in include_str!("operations.txt").lines() {
        let mut fields = line.split('#').next().unwrap().split_whitespace();
        let Some(access) = fields.next() else {
            continue;
        };
        assert!(matches!(access, "read" | "write"));
        let module = fields.next().unwrap();
        for name in fields {
            let sig = methods
                .get(name)
                .unwrap_or_else(|| panic!("unknown operation {name}"));
            let method = &sig.ident;
            let mut params = Vec::new();
            let mut arguments = Vec::new();
            let mut parse = Vec::new();
            for input in &sig.inputs {
                let FnArg::Typed(p) = input else { continue };
                let Pat::Ident(ident) = &*p.pat else {
                    panic!("unexpected {name} argument")
                };
                let key = ident.ident.to_string();
                let key = key.trim_start_matches('_');
                match key {
                    "principal_key" | "principal" => {
                        arguments.push(quote!(&principal));
                        continue;
                    }
                    "actor_user_id" => {
                        arguments.push(quote!(Some(principal.as_str())));
                        continue;
                    }
                    "is_privileged" => {
                        arguments.push(quote!(true));
                        continue;
                    }
                    "include_adult" => {
                        arguments.push(quote!(false));
                        continue;
                    }
                    _ => {}
                }
                let id = format_ident!("arg_{}", key);
                let ty = &p.ty;
                let kind = ty.to_token_stream().to_string().replace(' ', "");
                let optional = kind.starts_with("Option<");
                let (owned, pass) = match kind.as_str() {
                    "IncidentCommand" => (quote!(IncidentInput), quote!(#id.into())),
                    "&str" => (quote!(String), quote!(#id.as_str())),
                    "Option<&str>" => (quote!(Option<String>), quote!(#id.as_deref())),
                    "&[String]" => (quote!(Vec<String>), quote!(#id.as_slice())),
                    _ => (quote!(#ty), quote!(#id)),
                };
                params.push(json!({"name":key,"type":kind,"required": !optional}));
                parse.push(quote! {let #id: #owned = argument(input, #key, #optional)?;});
                arguments.push(pass);
            }
            let entry = json!({"operation":name,"mode":access,"module":module,"arguments":params});
            assert!(inventory.insert(name, entry).is_none(), "duplicate {name}");
            arms.push(quote! {
                #name => {
                    #(#parse)*
                    if validate_only {return Ok(Value::Null);}
                    let result = self.control.#method(#(#arguments),*).await?;
                    serde_json::to_value(result).map_err(|_| MonarrError::Internal("operation response encoding failed".into()))
                }
            });
        }
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let routes: Vec<[String; 4]> = serde_json::from_str(include_str!("workflows.json")).unwrap();
    let mut workflows = BTreeMap::new();
    for [kind, target, names, guidance] in &routes {
        match kind.as_str() {
            "operation" => assert!(inventory.contains_key(target.as_str()), "missing {target}"),
            "tool" => assert!(target.starts_with("monarr_")),
            "session" | "secret" | "internal" | "transport" => assert!(target.is_empty()),
            _ => panic!("invalid workflow type {kind}"),
        }
        for method in names.split_whitespace() {
            assert!(
                methods.contains_key(method) && !inventory.contains_key(method),
                "invalid workflow {method}"
            );
            let row = json!({"method":method,"kind":kind,"target":target,"guidance":guidance});
            assert!(
                workflows.insert(method, row).is_none(),
                "duplicate workflow {method}"
            );
        }
    }
    fs::write(
        out.join("workflows.json"),
        serde_json::to_vec(&workflows).unwrap(),
    )
    .unwrap();
    let code = quote! {
        impl McpServer {
            pub(crate) async fn native_operation(&self, operation: &str, input: &Value, validate_only: bool) -> Result<Value> {
                let principal = self.mcp_principal();
                match operation {
                    #(#arms,)*
                    _ => Err(invalid()),
                }
            }
        }
    };
    fs::write(out.join("native_operations.rs"), code.to_string()).unwrap();
    fs::write(
        out.join("native_operations.json"),
        serde_json::to_vec(&inventory).unwrap(),
    )
    .unwrap();
}
