//! Offline evaluation of the pinned contract matrix. A route candidate is
//! deliberately separate from an installation's scoped, versioned evidence.
use super::{digest, report};
use anyhow::{bail, ensure, Context, Result};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use syn::{Expr, Lit, Stmt};

const APPS: [(&str, &str, usize); 5] = [
    ("Sonarr", "07", 226),
    ("Radarr", "07", 228),
    ("Seerr", "08", 217),
    ("Lidarr", "10", 226),
    ("Prowlarr", "03", 118),
];

type Routes = HashSet<(String, String)>;
type Row = BTreeMap<String, String>;

fn rows(path: &Path) -> Result<Vec<Row>> {
    let mut csv = csv::Reader::from_path(path)?;
    let fields = csv.headers()?;
    ensure!(
        fields.len() == fields.iter().collect::<HashSet<_>>().len(),
        "duplicate CSV column"
    );
    Ok(csv.deserialize().collect::<csv::Result<_>>()?)
}

fn test_functions(items: &[syn::Item], names: &mut HashSet<String>) {
    for item in items {
        match item {
            syn::Item::Fn(f)
                if f.attrs.iter().any(|attr| {
                    attr.path()
                        .segments
                        .last()
                        .is_some_and(|s| s.ident == "test")
                }) =>
            {
                names.insert(f.sig.ident.to_string());
            }
            syn::Item::Mod(m) => {
                if let Some((_, items)) = &m.content {
                    test_functions(items, names);
                }
            }
            _ => {}
        }
    }
}

fn field<'a>(item: &'a Value, key: &str) -> Result<&'a str> {
    item[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("missing {key}"))
}

fn template(path: &str) -> String {
    static WILDCARD: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    WILDCARD
        .get_or_init(|| Regex::new(r"\{[^}]+\}").unwrap())
        .replace_all(path.trim_end_matches('/'), "{}")
        .into_owned()
}

// Walk actual method calls, so examples in comments and handler arguments
// cannot count as routes. Unknown builder patterns require a deliberate review.
fn router(source: &str, prowlarr: bool) -> Result<Routes> {
    let name = if prowlarr {
        "prowlarr_router"
    } else {
        "router"
    };
    let file = syn::parse_file(source)?;
    let mut functions = file.items.iter().filter_map(|item| match item {
        syn::Item::Fn(f) if f.sig.ident == name => Some(f),
        _ => None,
    });
    let f = functions.next().context("missing router")?;
    ensure!(functions.next().is_none(), "multiple router definitions");
    let [Stmt::Expr(body, None)] = f.block.stmts.as_slice() else {
        bail!("unexpected router body")
    };
    let mut expr = body;
    let mut result = Routes::new();
    while let Expr::MethodCall(call) = expr {
        expr = &call.receiver;
        if call.method == "layer" {
            continue;
        }
        ensure!(
            call.method == "route" && call.args.len() == 2,
            "unexpected router method"
        );
        let Expr::Lit(syn::ExprLit {
            lit: Lit::Str(literal),
            ..
        }) = &call.args[0]
        else {
            bail!("dynamic route")
        };
        let path = literal.value();
        let path = if prowlarr {
            path.strip_prefix("/prowlarr")
                .context("Prowlarr mount changed")?
        } else {
            &path
        };
        let mut handler = &call.args[1];
        loop {
            let (verb, previous) = match handler {
                Expr::Call(start) => {
                    let Expr::Path(func) = start.func.as_ref() else {
                        bail!("dynamic route handler")
                    };
                    (
                        func.path
                            .segments
                            .last()
                            .context("missing handler")?
                            .ident
                            .to_string(),
                        None,
                    )
                }
                Expr::MethodCall(next) => (next.method.to_string(), Some(next.receiver.as_ref())),
                _ => bail!("unrecognized route handler"),
            };
            ensure!(
                matches!(
                    verb.as_str(),
                    "get" | "post" | "put" | "patch" | "delete" | "head" | "options"
                ),
                "unexpected route method {verb}"
            );
            result.insert((verb.to_uppercase(), template(path)));
            match previous {
                Some(prev) => handler = prev,
                None => break,
            }
        }
    }
    ensure!(
        matches!(expr,Expr::Call(call) if matches!(call.func.as_ref(),Expr::Path(path) if path.path.segments.last().is_some_and(|s|s.ident=="new")))
            && !result.is_empty(),
        "unexpected router base"
    );
    Ok(result)
}

fn routes(root: &Path, app: &str) -> Result<Routes> {
    let name = if app == "Prowlarr" {
        "prowlarr_routes.rs".into()
    } else {
        format!("{}_compat.rs", app.to_lowercase())
    };
    let file = root.join("crates/monarr-web/src").join(&name);
    if app == "Lidarr" && !file.try_exists()? {
        return Ok(Routes::new());
    }
    router(&fs::read_to_string(file)?, app == "Prowlarr")
        .with_context(|| format!("check {name} router"))
}

fn valid_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

// Mirror Python's sorted, ASCII-escaped JSON, including spaces. Only the
// records with new reference inputs should change their fingerprints.
fn fingerprint(record: &Value) -> Result<String> {
    fn encode(v: &Value) -> String {
        match v {
            Value::Object(map) => {
                let mut fields = map
                    .iter()
                    .map(|(k, v)| format!("{}: {}", encode(&json!(k)), encode(v)))
                    .collect::<Vec<_>>();
                fields.sort();
                return format!("{{{}}}", fields.join(", "));
            }
            Value::Array(items) => {
                return format!(
                    "[{}]",
                    items.iter().map(encode).collect::<Vec<_>>().join(", ")
                );
            }
            _ => {}
        }
        let mut encoded = String::new();
        for ch in v.to_string().encode_utf16() {
            if ch < 127 {
                encoded.push(ch as u8 as char)
            } else {
                encoded.push_str(&format!("\\u{ch:04x}"))
            }
        }
        encoded
    }
    ensure!(record.is_object(), "invalid capability");
    Ok(hex::encode(Sha256::digest(encode(record))))
}

#[derive(Default)]
struct Inventory {
    records: Vec<Value>,
    keys: HashMap<String, usize>,
}

impl Inventory {
    fn add(&mut self, record: Value) -> Result<()> {
        let key = field(&record, "key")?;
        ensure!(
            self.keys
                .insert(key.to_owned(), self.records.len())
                .is_none(),
            "duplicate operation {key}"
        );
        ensure!(
            matches!(
                field(&record, "disposition")?,
                "native" | "adapter" | "retained" | "uncovered"
            ),
            "invalid disposition for {key}"
        );
        self.records.push(record);
        Ok(())
    }

    fn bind_inputs(&mut self) -> Result<()> {
        for record in &mut self.records {
            record
                .as_object_mut()
                .context("invalid capability")?
                .remove("fingerprint");
            if let Some(tests) = record.get_mut("tests").and_then(Value::as_array_mut) {
                tests.sort_by(|a, b| {
                    a["path"]
                        .as_str()
                        .cmp(&b["path"].as_str())
                        .then_with(|| a["test"].as_str().cmp(&b["test"].as_str()))
                });
            }
            record["fingerprint"] = json!(fingerprint(record)?);
        }
        Ok(())
    }

    fn api(&mut self, root: &Path, evidence: &Path) -> Result<Value> {
        let refs = report(&evidence.join("specs.json"))?;
        let refs = refs.as_array().context("invalid specification inventory")?;
        ensure!(refs.len() == APPS.len(), "unexpected API scope");
        let mut sources = HashMap::new();
        let mut routers = Map::new();
        for (app, phase, _) in APPS {
            let spec = refs
                .iter()
                .find(|r| r["name"] == app)
                .context("missing API specification")?;
            let paths = routes(root, app)?;
            let folded: Routes = paths
                .iter()
                .map(|(v, p)| (v.clone(), p.to_lowercase()))
                .collect();
            let hash = field(spec, "sha256")?;
            ensure!(
                valid_sha256(hash),
                "invalid specification SHA-256 for {app}"
            );
            sources.insert(app, (phase, field(spec, "revision")?, hash, paths, folded));
            routers.insert(app.into(), json!({"operations":0,"case_sensitive":0}));
        }
        let (mut matches, mut candidates, mut exact) = (0usize, 0usize, 0usize);
        for row in rows(&evidence.join("API-matrix.csv"))? {
            let get = |k: &str| {
                row.get(k)
                    .map(String::as_str)
                    .with_context(|| format!("missing API column {k}"))
            };
            let (app, verb, path) = (
                get("Upstream")?,
                get("Operation")?,
                get("Versioned API path")?,
            );
            let (phase, revision, hash, paths, folded) =
                sources.get(app).context("unrecognized API")?;
            let source = get("Upstream specification")?;
            ensure!(source.contains(*revision), "spec drift for {app}");
            let taken = get("Monarr router")?;
            let matched = !taken.is_empty();
            ensure!(
                get("Comparison")?
                    == if matched {
                        "Same method and path template"
                    } else {
                        "No matching route"
                    },
                "invalid observation for {path}"
            );
            let sensitive = paths.contains(&(verb.into(), template(path)));
            let normalized = folded.contains(&(verb.into(), template(path).to_lowercase()));
            matches += usize::from(matched);
            exact += usize::from(sensitive);
            candidates += usize::from(normalized);
            let summary = &mut routers[app];
            summary["operations"] = json!(summary["operations"].as_u64().unwrap() + 1);
            summary["case_sensitive"] =
                json!(summary["case_sensitive"].as_u64().unwrap() + u64::from(sensitive));
            self.add(json!({
                "key":format!("{}.{}.{path}",app.to_lowercase(),verb.to_lowercase()), "phase":phase, "owner":"web",
                "disposition":if normalized {"native"} else {"uncovered"}, "case_sensitive":sensitive,
                "normalized":normalized, "version":revision, "source":source, "spec_sha256":hash,
                "precondition":"Authenticated scoped consumer on the pinned API",
                "required_result":format!("{verb} {path} matches response schema and durable effects"),
                "negative_case":"Invalid input and missing permission yield the reference error without effects",
                "observation":if matched {taken}else{"unmatched"}, "evidence":"observed", "last_verified":null
            }))?;
        }
        for (app, _, total) in APPS {
            ensure!(
                routers[app]["operations"] == total,
                "review API baseline for {app}"
            );
        }
        ensure!(matches == 196, "review API match baseline");
        Ok(
            json!({"routers":routers,"api":self.records.len(),"baseline_path_candidates":matches,
            "path_candidates":candidates,"unmatched":self.records.len()-candidates,"case_sensitive":exact}),
        )
    }

    fn workflows(&mut self, root: &Path, evidence: &Path) -> Result<usize> {
        let mut plans = BTreeMap::new();
        for entry in fs::read_dir(evidence.parent().context("missing plans")?)? {
            let path = entry?.path();
            let Some((phase, _)) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.split_once('-'))
            else {
                continue;
            };
            if path.extension().is_some_and(|x| x == "md")
                && phase.len() == 2
                && phase.bytes().all(|b| b.is_ascii_digit())
            {
                ensure!(
                    plans
                        .insert(phase.to_owned(), path.strip_prefix(root)?.to_owned())
                        .is_none(),
                    "ambiguous phase {phase}"
                );
            }
        }
        let mut covered = HashSet::new();
        for row in rows(&evidence.join("workflows.csv"))? {
            let fields = [
                "key",
                "phase",
                "owner",
                "disposition",
                "precondition",
                "required_result",
                "negative_case",
            ];
            ensure!(
                row.len() == fields.len()
                    && fields
                        .iter()
                        .all(|&k| row.get(k).is_some_and(|v| !v.trim().is_empty())),
                "unexpected or incomplete workflow columns"
            );
            ensure!(
                row["owner"] != "web",
                "web operations belong in API-matrix.csv"
            );
            let mut record = json!(row);
            let key = field(&record, "key")?;
            covered.insert(key.split('.').next().unwrap().replace('_', ""));
            record["source"] = json!(plans
                .get(field(&record, "phase")?)
                .context("missing phase plan")?);
            record["version"] = Value::Null;
            record["evidence"] = json!("unknown");
            record["last_verified"] = Value::Null;
            self.add(record)?;
        }
        let types = fs::read_to_string(root.join("crates/monarr-transition/src/types.rs"))?;
        let variants = types
            .split_once("impl UpstreamAppKind {")
            .and_then(|(_, s)| s.split_once("];"))
            .context("missing discovery list")?
            .0;
        let detected: HashSet<_> = Regex::new(r"Self::(\w+)")?
            .captures_iter(variants)
            .map(|c| c[1].to_lowercase())
            .collect();
        ensure!(
            !detected.is_empty() && detected.is_subset(&covered),
            "missing workflows for {:?}",
            detected.difference(&covered).collect::<Vec<_>>()
        );
        self.link_fixtures(root, evidence)?;
        Ok(detected.len())
    }

    fn link_fixtures(&mut self, root: &Path, evidence: &Path) -> Result<()> {
        let mut files = HashMap::new();
        for row in rows(&evidence.join("fixtures.csv"))? {
            let item = json!(row);
            let (key, source, name) = (
                field(&item, "key")?,
                field(&item, "path")?,
                field(&item, "test")?,
            );
            let index = self.keys.get(key).context("unknown fixture key")?;
            let path = root.join(source).canonicalize()?;
            ensure!(
                path.starts_with(root)
                    && path.is_file()
                    && path.extension().is_some_and(|s| s == "rs"),
                "unexpected fixture location"
            );
            if !files.contains_key(source) {
                let src = fs::read_to_string(path)?;
                let mut names = HashSet::new();
                test_functions(&syn::parse_file(&src)?.items, &mut names);
                files.insert(
                    source.to_owned(),
                    (names, hex::encode(Sha256::digest(src.as_bytes()))),
                );
            }
            let (names, hash) = &files[source];
            ensure!(names.contains(name), "missing fixture {source} {name}");
            let tests = self.records[*index]
                .as_object_mut()
                .unwrap()
                .entry("tests")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .unwrap();
            let test = json!({"path":source,"test":name,"sha256":hash});
            ensure!(!tests.contains(&test), "duplicate fixture {key} {name}");
            tests.push(test);
        }
        self.bind_inputs()
    }
}

// A successful command reply is insufficient. Compare the artifact at a
// controlled destination and the contents of an independent restore.
fn backup_outcome(proof: &Value) -> &'static str {
    let hash = |key: &str| {
        proof
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| valid_sha256(s))
    };
    if proof.get("after_sha256") == Some(&Value::Null)
        || proof.get("restored_sha256") == Some(&Value::Null)
    {
        return "failed";
    }
    let Some(after) = hash("after_sha256") else {
        return "unknown";
    };
    if hash("before_sha256") == Some(after) {
        return "failed";
    }
    if proof.get("before_sha256") != Some(&Value::Null) && hash("before_sha256").is_none() {
        return "unknown";
    }
    match (hash("source_sha256"), hash("restored_sha256")) {
        (Some(source), Some(restored)) if source == restored => "passed",
        (Some(_), Some(_)) => "failed",
        _ => "unknown",
    }
}

fn overlay(known: &Inventory, data: &Value) -> Result<Vec<Value>> {
    let mut seen = HashSet::new();
    let mut observations = Vec::new();
    let mut required = Vec::new();
    let mut consumers = HashMap::<String, Vec<usize>>::new();
    let mut ready = Vec::new();
    for item in data.as_array().context("overlay must be an array")? {
        let (instance, consumer, key) = (
            field(item, "instance")?,
            field(item, "consumer")?,
            field(item, "key")?,
        );
        ensure!(
            seen.insert((instance, consumer, key)),
            "duplicate observation scope"
        );
        let cap = &known.records[*known.keys.get(key).context("unknown capability")?];
        let inventory = field(item, "inventory")?;
        ensure!(
            matches!(
                inventory,
                "unknown"
                    | "denied"
                    | "partial"
                    | "unavailable"
                    | "disabled"
                    | "missing_root"
                    | "empty"
                    | "complete"
            ),
            "unrecognized inventory state"
        );
        let opt = |key| item.get(key).map_or(Ok("unknown"), |_| field(item, key));
        let mut outcome = opt("outcome")?;
        ensure!(
            matches!(outcome, "passed" | "failed" | "unsupported" | "unknown"),
            "unrecognized outcome"
        );
        let current = field(cap, "fingerprint")? == item["fingerprint"]
            && ["version", "inputs_digest"]
                .iter()
                .all(|&k| field(item, k).is_ok() && item[k] == item[format!("tested_{k}")]);
        let mut state = if current { opt("evidence")? } else { "unknown" };
        ensure!(
            matches!(
                state,
                "unknown" | "observed" | "fixture" | "isolated" | "target"
            ),
            "unknown evidence"
        );
        if !matches!(inventory, "empty" | "complete") || field(item, "verified_revision").is_err() {
            state = "unknown";
        }
        if state == "unknown"
            || inventory == "empty"
            || (state == "observed" && outcome == "passed")
        {
            outcome = "unknown";
        }
        let backup = matches!(key, "sonarr.v3.command.backup" | "radarr.v3.command.backup");
        if backup && outcome == "passed" {
            outcome = backup_outcome(&item["backup"]);
        }
        let mut dependencies = BTreeSet::new();
        if let Some(deps) = item.get("depends_on") {
            for dep in deps.as_array().context("depends_on must be an array")? {
                let hash = dep
                    .as_str()
                    .filter(|s| valid_sha256(s))
                    .context("invalid dependency SHA-256")?;
                ensure!(dependencies.insert(hash), "duplicate dependency");
            }
        }
        let mut result = json!({"key":key,"instance":instance,"consumer":consumer,"inventory":inventory,
            "evidence":state,"outcome":outcome,"revision":if state=="unknown"{&Value::Null}else{&item["verified_revision"]},
            "disposition":cap["disposition"]});
        let index = observations.len();
        required.push(dependencies.len());
        if outcome == "passed" {
            // Pin the exact scoped proof. Even a fresh pass on another
            // version cannot silently satisfy an older consumer.
            let proof = json!({"result":result,"fingerprint":cap["fingerprint"],
                "version":item["version"],"inputs_digest":item["inputs_digest"],
                "depends_on":dependencies, "backup":backup.then_some(&item["backup"])});
            let hash = fingerprint(&proof)?;
            result["observation_sha256"] = json!(hash);
            if dependencies.is_empty() {
                ready.push(hash);
            }
            for dep in dependencies {
                consumers.entry(dep.to_owned()).or_default().push(index);
            }
        }
        observations.push(result);
    }
    // Resolve in dependency order, preserving the input order in the report.
    // Missing, stale and cyclic proofs never reach the ready set.
    while let Some(hash) = ready.pop() {
        for index in consumers.remove(&hash).unwrap_or_default() {
            required[index] -= 1;
            if required[index] == 0 {
                ready.push(field(&observations[index], "observation_sha256")?.to_owned());
            }
        }
    }
    for (count, row) in required.into_iter().zip(&mut observations) {
        if count != 0 && row["outcome"] == "passed" {
            row["evidence"] = json!("unknown");
            row["outcome"] = json!("unknown");
            row["revision"] = Value::Null;
            row.as_object_mut().unwrap().remove("observation_sha256");
        }
    }
    Ok(observations)
}

fn candidate(root: &Path) -> Result<Value> {
    let run = |exe: &str, args: &[&str]| -> Result<String> {
        let out = Command::new(exe).args(args).current_dir(root).output()?;
        ensure!(
            out.status.success(),
            "{exe} could not identify the candidate"
        );
        Ok(String::from_utf8(out.stdout)?)
    };
    let manifest = [
        "Cargo.toml",
        "Cargo.lock",
        "Dockerfile",
        "docker-compose.yml",
        "docker-compose.usenet.yml",
        "scripts/build_ui_wasm.sh",
        "scripts/monarr_css.rs",
        "scripts/monarr_js.rs",
        "scripts/monarr_wasm.rs",
        "crates/monarr-mcp/operations.txt",
        "crates/monarr-ui/Cargo.lock",
        "crates/monarr-web/src/ui/world_land.bin",
        "crates/monarr-web/src/ui/world_borders.bin",
        "crates/monarr-web/src/ui/world_fiber.bin",
    ];
    let inputs = run(
        "git",
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "crates",
            "bin",
            "docker/usenet",
        ],
    )?;
    let mut paths = manifest.into_iter().collect::<BTreeSet<_>>();
    for name in inputs.split_terminator('\0') {
        let path = root.join(name);
        if path.is_file()
            && !path.is_symlink()
            && (matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("rs" | "sql" | "wasm" | "js" | "css" | "html")
            ) || matches!(
                path.file_name().and_then(|f| f.to_str()),
                Some("Cargo.toml" | "Dockerfile")
            ))
        {
            paths.insert(name);
        }
    }
    let mut hash = Sha256::new();
    for name in paths {
        let path = root.join(name);
        ensure!(
            path.is_file() && !path.is_symlink() && path.canonicalize()?.starts_with(root),
            "invalid candidate source {name}"
        );
        hash.update(name.as_bytes());
        hash.update([0]);
        let mut contents = Sha256::new();
        let mut reader = fs::File::open(path)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = std::io::Read::read(&mut reader, &mut buf)?;
            if n == 0 {
                break;
            }
            contents.update(&buf[..n]);
        }
        hash.update(contents.finalize());
    }
    let manifest_data =
        fs::read_to_string(root.join("bin/monarr/Cargo.toml"))?.parse::<toml::Value>()?;
    let profiles = manifest_data
        .get("features")
        .and_then(toml::Value::as_table)
        .context("missing features")?;
    let mut closures = Map::new();
    for profile in ["default", "nas-mediacenter", "arr-ecosystem", "web"] {
        let mut pending = vec![profile];
        let mut active = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if let Some(deps) = profiles.get(name) {
                if active.insert(name) {
                    for dep in deps.as_array().context("invalid profile")? {
                        pending.push(dep.as_str().context("invalid feature")?);
                    }
                }
            }
        }
        closures.insert(profile.into(), json!(active));
    }
    let mut args = vec![
        "status",
        "--porcelain",
        "--",
        "crates",
        "bin",
        "docker/usenet",
    ];
    args.extend(manifest);
    Ok(json!({"base":run("git",&["rev-parse","HEAD"])?.trim(),
        "dirty":!run("git",&args)?.is_empty(),"rustc":run("rustc",&["-vV"])?.lines().collect::<Vec<_>>(),
        "source_sha256":hex::encode(hash.finalize()),"lock_sha256":digest(&root.join("Cargo.lock"))?,
        "declared_features":closures}))
}

pub fn evaluate_at(
    root: &Path,
    all: bool,
    with_candidate: bool,
    overlay_path: Option<&Path>,
) -> Result<Value> {
    let root = root.canonicalize()?;
    let evidence = root.join("docs/arr-rebuild/evidence");
    let mut known = Inventory::default();
    let mut out = known.api(&root, &evidence)?;
    let api = known.records.len();
    out["discovered"] = json!(known.workflows(&root, &evidence)?);
    out["workflows"] = json!(known.records.len() - api);
    out["workflows_with_tests"] = json!(known
        .records
        .iter()
        .skip(api)
        .filter(|r| r["tests"].is_array())
        .count());
    if with_candidate {
        out["candidate"] = candidate(&root)?;
    }
    if let Some(path) = overlay_path {
        let file = path.canonicalize()?;
        ensure!(
            !file.starts_with(&root) && file.is_file(),
            "overlay must be a file outside the checkout"
        );
        out["observations"] = Value::Array(overlay(&known, &report(&file)?)?);
    }
    if all {
        out["capabilities"] = Value::Array(known.records);
    }
    Ok(out)
}

pub fn evaluate(all: bool, with_candidate: bool, overlay_path: Option<&Path>) -> Result<Value> {
    let root = std::env::current_dir()?;
    evaluate_at(&root, all, with_candidate, overlay_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_real_test_functions_can_supply_evidence() -> Result<()> {
        let source = r##"// #[test] fn stale() {}
            const EXAMPLE: &str = "#[test] fn copied() {}";
            fn helper() {}
            mod inner { #[tokio::test] async fn active() {} }
        "##;
        let mut names = HashSet::new();
        test_functions(&syn::parse_file(source)?.items, &mut names);
        assert_eq!(names, HashSet::from(["active".to_owned()]));
        Ok(())
    }
    #[test]
    fn router_distinguishes_methods_mounts_and_comments() -> Result<()> {
        let paths = router(
            r#"pub fn prowlarr_router() -> Router {
             // .route("/fake", get(hidden))
             Router::new().route("/prowlarr/item/{id}/",get(read).delete(remove))
        }"#,
            true,
        )?;
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&("DELETE".into(), "/item/{}".into())));
        assert!(router(
            "pub fn router() -> Router { Router::new().route(dynamic, get(handler)) }",
            false
        )
        .is_err());
        Ok(())
    }
    fn observation(known: &Inventory, key: &str) -> Value {
        json!({"instance":"i","consumer":"c","key":key,"inventory":"complete","outcome":"passed",
            "evidence":"fixture","fingerprint":known.records[known.keys[key]]["fingerprint"],"version":"a","tested_version":"a",
            "inputs_digest":"d","tested_inputs_digest":"d","verified_revision":"commit"})
    }

    #[test]
    fn overlay_invalidates_obsolete_or_incomplete_evidence() -> Result<()> {
        let mut known = Inventory::default();
        known.add(json!({"key":"mock","disposition":"native"}))?;
        known.bind_inputs()?;
        let mut entry = observation(&known, "mock");
        assert_eq!(overlay(&known, &json!([entry]))?[0]["outcome"], "passed");
        assert!(overlay(&known, &json!([entry, entry])).is_err());
        for key in [
            "fingerprint",
            "version",
            "inputs_digest",
            "verified_revision",
        ] {
            let mut stale = entry.clone();
            stale[key] = Value::Null;
            let result = overlay(&known, &json!([stale]))?;
            assert_eq!(result[0]["outcome"], "unknown");
            assert!(result[0]["revision"].is_null());
        }
        for status in [
            "denied",
            "partial",
            "unknown",
            "unavailable",
            "disabled",
            "missing_root",
        ] {
            entry["inventory"] = json!(status);
            let result = overlay(&known, &json!([entry]))?;
            assert_eq!(result[0]["inventory"], status);
            assert_eq!(result[0]["evidence"], "unknown");
        }
        entry["inventory"] = json!("empty");
        let result = overlay(&known, &json!([entry]))?;
        assert_eq!(result[0]["evidence"], "fixture");
        assert_eq!(result[0]["outcome"], "unknown");
        entry["inventory"] = json!("complete");
        entry["evidence"] = json!("observed");
        assert_eq!(overlay(&known, &json!([entry]))?[0]["outcome"], "unknown");
        Ok(())
    }

    #[test]
    fn fixture_and_dependency_changes_are_scoped_and_transitive() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        fs::write(
            root.join("fixtures.csv"),
            "key,path,test\nsource,checks.rs,active\n",
        )?;
        let read = |source: &str| -> Result<Inventory> {
            fs::write(root.join("checks.rs"), source)?;
            let mut known = Inventory::default();
            for key in ["source", "consumer", "downstream", "unrelated"] {
                known.add(json!({"key":key,"disposition":"native"}))?;
            }
            known.link_fixtures(&root, &root)?;
            Ok(known)
        };
        let known = read("#[test] fn active() {}")?;
        let mut source = observation(&known, "source");
        let mut consumer = observation(&known, "consumer");
        let mut downstream = observation(&known, "downstream");
        let unrelated = observation(&known, "unrelated");
        consumer["depends_on"] =
            json!([overlay(&known, &json!([source]))?[0]["observation_sha256"]]);
        downstream["depends_on"] =
            json!([overlay(&known, &json!([consumer, source]))?[0]["observation_sha256"]]);
        let rows = json!([downstream, consumer, source, unrelated]);
        let ok = overlay(&known, &rows)?;
        assert!(ok.iter().all(|row| row["outcome"] == "passed"));
        let changed = read("#[test] fn active() { assert!(false); }")?;
        let stale = overlay(&changed, &rows)?;
        assert!(stale[..3]
            .iter()
            .all(|row| row["outcome"] == "unknown" && row.get("observation_sha256").is_none()));
        assert_eq!(stale[3], ok[3]);
        source["version"] = json!("b");
        source["tested_version"] = json!("b");
        let fresh = overlay(&known, &json!([downstream, consumer, source, unrelated]))?;
        assert_eq!(fresh[2]["outcome"], "passed");
        assert_eq!(fresh[0]["outcome"], "unknown");
        assert_eq!(fresh[1]["outcome"], "unknown");
        assert_eq!(fresh[3], ok[3]);
        assert!(read("fn active() {}").is_err());
        Ok(())
    }

    #[test]
    fn backup_needs_new_artifact_and_matching_independent_restore() -> Result<()> {
        for key in ["sonarr.v3.command.backup", "radarr.v3.command.backup"] {
            let mut known = Inventory::default();
            known.add(json!({"key":key,"disposition":"native"}))?;
            known.bind_inputs()?;
            let mut entry = observation(&known, key);
            assert_eq!(overlay(&known, &json!([entry]))?[0]["outcome"], "unknown");
            entry["backup"] = json!({"before_sha256":null,"after_sha256":"a".repeat(64),
                "source_sha256":"b".repeat(64),"restored_sha256":"b".repeat(64)});
            assert_eq!(overlay(&known, &json!([entry]))?[0]["outcome"], "passed");
            for (field, value, expected) in [
                ("before_sha256", json!("a".repeat(64)), "failed"),
                ("after_sha256", Value::Null, "failed"),
                ("restored_sha256", json!("c".repeat(64)), "failed"),
                ("source_sha256", json!("bad"), "unknown"),
            ] {
                let mut bad = entry.clone();
                bad["backup"][field] = value;
                let result = overlay(&known, &json!([bad]))?;
                assert_eq!(result[0]["outcome"], expected);
                assert!(result[0].get("observation_sha256").is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn evaluate_at_resolves_explicit_repo_root_and_rejects_in_tree_overlay() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = evaluate_at(&root, true, false, None)?;
        assert!(out["workflows"].as_u64().is_some_and(|n| n > 0));
        let caps = out["capabilities"]
            .as_array()
            .context("missing capabilities")?;
        assert!(caps.iter().any(|c| c["key"] == "sonarr.monitor"));
        assert!(caps.iter().any(|c| c["key"] == "sabnzbd.native"));
        let in_tree = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(evaluate_at(&root, false, false, Some(&in_tree)).is_err());
        Ok(())
    }
}
