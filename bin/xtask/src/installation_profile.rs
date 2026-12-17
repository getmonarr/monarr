//! Local offline intake check for one explicit redacted installation manifest.
//! Reuses the canonical coverage evaluator and never performs live reads,
//! authentication, shell execution, or qualification claims.
use super::{coverage, report};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

const SECRET_KEYS: [&str; 13] = [
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "private_key",
    "vault_key",
    "auth_header",
    "cookie",
    "credential",
    "passphrase",
    "bearer",
];

const SECRET_PREFIXES: [&str; 10] = [
    "Bearer ",
    "Basic ",
    "-----BEGIN ",
    "ghp_",
    "gho_",
    "glpat-",
    "sk-",
    "AKIA",
    "xoxb-",
    "xoxp-",
];

fn valid_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn valid_digest(s: &str) -> bool {
    valid_sha256(s) || s.strip_prefix("sha256:").is_some_and(valid_sha256)
}

fn non_empty_str<'a>(obj: &'a Value, key: &str, ctx: &str) -> Result<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing or empty {key} in {ctx}"))
}

fn require_bool(obj: &Value, key: &str, ctx: &str) -> Result<bool> {
    obj.get(key)
        .and_then(Value::as_bool)
        .with_context(|| format!("missing boolean {key} in {ctx}"))
}

fn looks_like_filesystem_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    let win_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    s.starts_with('/')
        || s.starts_with("~/")
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with("\\\\")
        || s.contains("/../")
        || s.contains("\\..\\")
        || s.ends_with("/..")
        || win_drive
}

fn has_embedded_url_credentials(s: &str) -> bool {
    if let Some((_, rest)) = s.split_once("://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        return authority.contains('@');
    }
    false
}

fn reject_secrets_and_paths(value: &Value) -> Result<()> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                ensure!(
                    !SECRET_KEYS.iter().any(|bad| lower.contains(bad)),
                    "secret-like field {k} is not allowed in redacted manifest"
                );
                reject_secrets_and_paths(v)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                reject_secrets_and_paths(item)?;
            }
        }
        Value::String(s) => {
            ensure!(
                !SECRET_PREFIXES.iter().any(|prefix| s.starts_with(prefix)),
                "secret-like value is not allowed in redacted manifest"
            );
            ensure!(
                !has_embedded_url_credentials(s),
                "embedded URL credentials are not allowed in redacted manifest"
            );
            ensure!(
                !looks_like_filesystem_path(s),
                "arbitrary filesystem path {s} is not allowed in redacted manifest"
            );
        }
        _ => {}
    }
    Ok(())
}

fn check_instance_and_revision(
    obj: &Value,
    expected_instance: &str,
    expected_revision: &str,
    ctx: &str,
) -> Result<()> {
    if let Some(inst) = obj.get("instance_id").filter(|v| !v.is_null()) {
        let inst = inst
            .as_str()
            .with_context(|| format!("invalid instance_id in {ctx}"))?;
        ensure!(
            inst == expected_instance,
            "ambiguous instance_id {inst} in {ctx}"
        );
    }
    if let Some(rev) = obj.get("revision").filter(|v| !v.is_null()) {
        let rev = rev
            .as_str()
            .with_context(|| format!("invalid revision in {ctx}"))?;
        ensure!(rev == expected_revision, "mixed revision {rev} in {ctx}");
    }
    Ok(())
}

struct ModuleState {
    enabled: bool,
    verified: bool,
}

struct HelperState {
    enabled: bool,
    verified: bool,
}

struct PendingWorkflow<'a> {
    id: &'a str,
    canonical_disposition: Value,
    ownership: &'a str,
    fallback_policy: &'a str,
    holds: BTreeSet<String>,
}

struct OwnershipGraphContext<'a> {
    instance_id: &'a str,
    revision: &'a str,
    ui_verified: bool,
    ui_bundle_mismatch: bool,
    modules: &'a HashMap<&'a str, ModuleState>,
    helpers: &'a HashMap<&'a str, HelperState>,
    mounts: &'a HashMap<&'a str, bool>,
    canonical_workflows: &'a BTreeMap<&'a str, &'a Value>,
    declared_workflows: &'a HashMap<&'a str, Option<&'a str>>,
}

struct ReturnPointEntry {
    owner_id: String,
    workflow_id: Option<String>,
    reference: Option<String>,
}

struct OwnershipGraphSummary {
    owner_count: usize,
    consumer_count: usize,
    dependency_count: usize,
    holds: BTreeSet<String>,
    global_holds: BTreeSet<String>,
    workflow_holds: HashMap<String, BTreeSet<String>>,
    return_points: Vec<ReturnPointEntry>,
}

enum HoldTarget<'a> {
    Global,
    Node(&'a str),
    Workflow(&'a str),
}

fn record_hold<'a>(
    holds: &mut BTreeSet<String>,
    targeted: &mut Vec<(HoldTarget<'a>, String)>,
    target: HoldTarget<'a>,
    hold: impl Into<String>,
) {
    let hold = hold.into();
    holds.insert(hold.clone());
    targeted.push((target, hold));
}

fn check_component_ref<'a>(
    component_type: &str,
    component: &str,
    node_id: &'a str,
    prefix: &str,
    holds: &mut BTreeSet<String>,
    targeted: &mut Vec<(HoldTarget<'a>, String)>,
    ctx: &OwnershipGraphContext<'_>,
) -> Result<()> {
    match component_type {
        "module" => match ctx.modules.get(component) {
            None => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unknown_component:{node_id}"),
                );
            }
            Some(state) if !state.enabled => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_disabled_component:{node_id}"),
                );
            }
            Some(state) if !state.verified => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unverified_component:{node_id}"),
                );
            }
            Some(_) => {}
        },
        "helper" => match ctx.helpers.get(component) {
            None => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unknown_component:{node_id}"),
                );
            }
            Some(state) if !state.enabled => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_disabled_component:{node_id}"),
                );
            }
            Some(state) if !state.verified => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unverified_component:{node_id}"),
                );
            }
            Some(_) => {}
        },
        "ui" => {
            if component != "ui" {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unknown_component:{node_id}"),
                );
            } else if !ctx.ui_verified {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unverified_component:{node_id}"),
                );
            } else if ctx.ui_bundle_mismatch {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_stale_ui_bundle:{node_id}"),
                );
            }
        }
        "mount" => match ctx.mounts.get(component) {
            None => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unknown_component:{node_id}"),
                );
            }
            Some(false) => {
                record_hold(
                    holds,
                    targeted,
                    HoldTarget::Node(node_id),
                    format!("{prefix}_unverified_component:{node_id}"),
                );
            }
            Some(true) => {}
        },
        _ => bail!("invalid component_type {component_type} for {node_id}"),
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Visiting,
    Visited,
}

fn dfs_cycle<'a>(
    node: &'a str,
    adj: &BTreeMap<&'a str, Vec<&'a str>>,
    state: &mut HashMap<&'a str, VisitState>,
) -> Result<()> {
    state.insert(node, VisitState::Visiting);
    if let Some(neighbors) = adj.get(node) {
        for &next in neighbors {
            match state.get(next).copied() {
                Some(VisitState::Visiting) => {
                    bail!("cycle detected in ownership_graph dependencies involving {next}");
                }
                Some(VisitState::Visited) => {}
                None => dfs_cycle(next, adj, state)?,
            }
        }
    }
    state.insert(node, VisitState::Visited);
    Ok(())
}

fn is_unknown_version(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "unknown"
            | "unspecified"
            | "unset"
            | "none"
            | "null"
            | "n/a"
            | "na"
            | "tbd"
            | "pending"
            | "?"
    )
}

fn sanitize_opaque_ref(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    if trimmed.starts_with('.')
        || trimmed.ends_with('.')
        || trimmed.starts_with('-')
        || trimmed.ends_with('-')
        || trimmed.contains("..")
    {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    if is_unknown_version(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if SECRET_KEYS.iter().any(|bad| lower.contains(bad))
        || SECRET_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn resolve_affected_workflows<'a>(
    target: HoldTarget<'a>,
    declared_workflows: &HashMap<&'a str, Option<&'a str>>,
    owner_to_wf: &HashMap<&'a str, &'a str>,
    consumer_targets: &HashMap<&'a str, Vec<&'a str>>,
    reverse_deps: &HashMap<&'a str, Vec<&'a str>>,
) -> Option<BTreeSet<&'a str>> {
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    match target {
        HoldTarget::Global => return None,
        HoldTarget::Workflow(wf_id) => {
            if !declared_workflows.contains_key(wf_id) {
                return None;
            }
            visited.insert(wf_id);
            queue.push_back(wf_id);
        }
        HoldTarget::Node(node_id) => {
            visited.insert(node_id);
            queue.push_back(node_id);
        }
    }

    let mut affected = BTreeSet::new();
    while let Some(u) = queue.pop_front() {
        if declared_workflows.contains_key(u) {
            affected.insert(u);
        }
        if let Some(&wf_id) = owner_to_wf.get(u) {
            affected.insert(wf_id);
            if visited.insert(wf_id) {
                queue.push_back(wf_id);
            }
        }
        if let Some(dependents) = reverse_deps.get(u) {
            for &dep in dependents {
                if visited.insert(dep) {
                    queue.push_back(dep);
                }
            }
        }
        if let Some(targets) = consumer_targets.get(u) {
            for &t in targets {
                if visited.insert(t) {
                    queue.push_back(t);
                }
            }
        }
    }

    if affected.is_empty() {
        None
    } else {
        Some(affected)
    }
}

fn validate_ownership_graph(
    og: &Value,
    ctx: &OwnershipGraphContext<'_>,
) -> Result<OwnershipGraphSummary> {
    let og_obj = og
        .as_object()
        .context("ownership_graph must be an object")?;
    for k in og_obj.keys() {
        ensure!(
            matches!(
                k.as_str(),
                "strict" | "owners" | "consumers" | "dependencies" | "instance_id" | "revision"
            ),
            "unsupported field {k} in ownership_graph"
        );
    }
    check_instance_and_revision(og, ctx.instance_id, ctx.revision, "ownership_graph")?;
    if let Some(strict_val) = og.get("strict").filter(|v| !v.is_null()) {
        let strict = strict_val
            .as_bool()
            .context("ownership_graph.strict must be a boolean")?;
        ensure!(strict, "ownership_graph.strict cannot be false");
    }

    let mut holds = BTreeSet::new();
    let mut targeted_holds: Vec<(HoldTarget<'_>, String)> = Vec::new();
    let mut owner_fps: HashMap<&str, Option<&str>> = HashMap::new();
    let mut owner_to_wf: HashMap<&str, &str> = HashMap::new();
    let mut claimed_workflows: HashSet<&str> = HashSet::new();
    let mut action_links: Vec<(&str, &str)> = Vec::new();
    let mut all_nodes: BTreeSet<&str> = BTreeSet::new();
    let mut duplicate_owners: HashSet<&str> = HashSet::new();
    let mut owner_candidates: Vec<(&str, Option<&str>, bool, Option<String>)> = Vec::new();

    let raw_owners: &[Value] = match og.get("owners").filter(|v| !v.is_null()) {
        Some(v) => v
            .as_array()
            .context("ownership_graph.owners must be an array")?
            .as_slice(),
        None => &[],
    };
    if raw_owners.is_empty() {
        record_hold(
            &mut holds,
            &mut targeted_holds,
            HoldTarget::Global,
            "ownership_missing_owners",
        );
    }

    for item in raw_owners {
        let obj = item
            .as_object()
            .context("ownership_graph owner entry must be an object")?;
        for k in obj.keys() {
            ensure!(
                matches!(
                    k.as_str(),
                    "id" | "kind"
                        | "scope"
                        | "component_type"
                        | "component"
                        | "workflow_id"
                        | "return_point"
                        | "fingerprint"
                        | "verified"
                        | "instance_id"
                        | "revision"
                ),
                "unsupported field {k} in ownership_graph.owner"
            );
        }
        check_instance_and_revision(item, ctx.instance_id, ctx.revision, "ownership_graph.owner")?;
        let id = non_empty_str(item, "id", "ownership_graph.owner")?;
        ensure!(
            !id.contains('*') && !id.contains(',') && !id.chars().any(char::is_whitespace),
            "invalid owner id {id}"
        );
        let kind = non_empty_str(item, "kind", id)?;
        ensure!(
            matches!(kind, "workflow" | "action"),
            "invalid owner kind {kind} for {id}"
        );
        if item.get("scope").is_some_and(|v| !v.is_null()) {
            let _ = non_empty_str(item, "scope", id)?;
        }
        let component_type = non_empty_str(item, "component_type", id)?;
        let component = non_empty_str(item, "component", id)?;
        check_component_ref(
            component_type,
            component,
            id,
            "ownership",
            &mut holds,
            &mut targeted_holds,
            ctx,
        )?;

        let explicit_wf = match item.get("workflow_id").filter(|v| !v.is_null()) {
            Some(v) => Some(
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .with_context(|| format!("invalid workflow_id for owner {id}"))?,
            ),
            None => None,
        };
        let wf_ref = if kind == "workflow" {
            let mut valid_mapping = true;
            if let Some(wf_id) = explicit_wf {
                if wf_id != id {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Global,
                        format!("ownership_unknown_workflow:{id}"),
                    );
                    valid_mapping = false;
                }
            }
            let wf_id = explicit_wf.unwrap_or(id);
            if !ctx.declared_workflows.contains_key(wf_id) {
                record_hold(
                    &mut holds,
                    &mut targeted_holds,
                    HoldTarget::Global,
                    format!("ownership_unknown_workflow:{id}"),
                );
                valid_mapping = false;
            }
            if !claimed_workflows.insert(wf_id) {
                record_hold(
                    &mut holds,
                    &mut targeted_holds,
                    HoldTarget::Global,
                    format!("ownership_duplicate_owner:{wf_id}"),
                );
                valid_mapping = false;
            }
            if valid_mapping {
                owner_to_wf.insert(id, wf_id);
            }
            Some(wf_id)
        } else {
            match explicit_wf {
                Some(wf_id) => {
                    if !ctx.declared_workflows.contains_key(wf_id) {
                        record_hold(
                            &mut holds,
                            &mut targeted_holds,
                            HoldTarget::Global,
                            format!("ownership_unknown_workflow:{id}"),
                        );
                    } else {
                        action_links.push((id, wf_id));
                        owner_to_wf.insert(id, wf_id);
                    }
                    Some(wf_id)
                }
                None => {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Global,
                        format!("ownership_missing_workflow_id:{id}"),
                    );
                    None
                }
            }
        };

        let sanitized_return_ref = match item.get("return_point").filter(|v| !v.is_null()) {
            None => {
                record_hold(
                    &mut holds,
                    &mut targeted_holds,
                    HoldTarget::Node(id),
                    format!("ownership_missing_return_point:{id}"),
                );
                None
            }
            Some(val) => match val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                None if val.is_string() => {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Node(id),
                        format!("ownership_missing_return_point:{id}"),
                    );
                    None
                }
                None => {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Node(id),
                        format!("ownership_invalid_return_point:{id}"),
                    );
                    None
                }
                Some(s) => match sanitize_opaque_ref(s) {
                    Some(token) => Some(token),
                    None => {
                        record_hold(
                            &mut holds,
                            &mut targeted_holds,
                            HoldTarget::Node(id),
                            format!("ownership_invalid_return_point:{id}"),
                        );
                        None
                    }
                },
            },
        };

        let owner_verified = item.get("verified").and_then(Value::as_bool) == Some(true);
        if !owner_verified {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Node(id),
                format!("ownership_unverified_owner:{id}"),
            );
        }

        let fp_opt = if let Some(fp_val) = item.get("fingerprint").filter(|v| !v.is_null()) {
            let fp = fp_val
                .as_str()
                .with_context(|| format!("invalid fingerprint for owner {id}"))?;
            ensure!(valid_sha256(fp), "invalid fingerprint for owner {id}");
            if let Some(wf_id) = wf_ref {
                if let Some(canonical) = ctx.canonical_workflows.get(wf_id) {
                    if let Some(canonical_fp) = canonical
                        .get("fingerprint")
                        .and_then(Value::as_str)
                        .filter(|s| valid_sha256(s))
                    {
                        if fp != canonical_fp {
                            record_hold(
                                &mut holds,
                                &mut targeted_holds,
                                HoldTarget::Node(id),
                                format!("ownership_stale_fingerprint:{id}"),
                            );
                        }
                    }
                }
                if let Some(Some(wf_fp)) = ctx.declared_workflows.get(wf_id) {
                    if fp != *wf_fp {
                        record_hold(
                            &mut holds,
                            &mut targeted_holds,
                            HoldTarget::Node(id),
                            format!("ownership_stale_fingerprint:{id}"),
                        );
                    }
                }
            }
            Some(fp)
        } else {
            if kind == "workflow" {
                record_hold(
                    &mut holds,
                    &mut targeted_holds,
                    HoldTarget::Node(id),
                    format!("ownership_missing_fingerprint:{id}"),
                );
            }
            None
        };

        if owner_fps.insert(id, fp_opt).is_some() {
            duplicate_owners.insert(id);
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Global,
                format!("ownership_duplicate_owner:{id}"),
            );
        }
        owner_candidates.push((
            id,
            owner_to_wf.get(id).copied(),
            owner_verified,
            sanitized_return_ref,
        ));
        all_nodes.insert(id);
    }

    for wf_id in ctx.declared_workflows.keys() {
        if !claimed_workflows.contains(wf_id) {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Workflow(wf_id),
                format!("ownership_missing_owner:{wf_id}"),
            );
        }
    }

    let raw_consumers: &[Value] = match og.get("consumers").filter(|v| !v.is_null()) {
        Some(v) => v
            .as_array()
            .context("ownership_graph.consumers must be an array")?
            .as_slice(),
        None => &[],
    };
    if raw_consumers.is_empty() {
        record_hold(
            &mut holds,
            &mut targeted_holds,
            HoldTarget::Global,
            "ownership_missing_consumers",
        );
    }
    let mut seen_consumers = HashSet::new();
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut consumer_edges: Vec<(&str, &str, Option<&str>)> = Vec::new();
    let mut consumer_targets: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut reverse_deps: HashMap<&str, Vec<&str>> = HashMap::new();

    for item in raw_consumers {
        let obj = item
            .as_object()
            .context("ownership_graph consumer entry must be an object")?;
        for k in obj.keys() {
            ensure!(
                matches!(
                    k.as_str(),
                    "id" | "version"
                        | "component_type"
                        | "component"
                        | "consumes"
                        | "fingerprint"
                        | "verified"
                        | "instance_id"
                        | "revision"
                ),
                "unsupported field {k} in ownership_graph.consumer"
            );
        }
        check_instance_and_revision(
            item,
            ctx.instance_id,
            ctx.revision,
            "ownership_graph.consumer",
        )?;
        let id = non_empty_str(item, "id", "ownership_graph.consumer")?;
        ensure!(
            !id.contains('*') && !id.contains(',') && !id.chars().any(char::is_whitespace),
            "invalid consumer id {id}"
        );
        if !seen_consumers.insert(id) {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Global,
                format!("ownership_duplicate_consumer:{id}"),
            );
        }
        if owner_fps.contains_key(id) {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Global,
                format!("ownership_duplicate_node:{id}"),
            );
        }
        all_nodes.insert(id);

        match item.get("version").and_then(Value::as_str).map(str::trim) {
            Some(ver)
                if !ver.is_empty()
                    && !ver.contains('*')
                    && !ver.contains(',')
                    && !ver.chars().any(char::is_whitespace) =>
            {
                if is_unknown_version(ver) {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Node(id),
                        format!("ownership_unknown_consumer_version:{id}"),
                    );
                }
            }
            _ => {
                record_hold(
                    &mut holds,
                    &mut targeted_holds,
                    HoldTarget::Node(id),
                    format!("ownership_missing_consumer_version:{id}"),
                );
            }
        }

        let component_type = non_empty_str(item, "component_type", id)?;
        let component = non_empty_str(item, "component", id)?;
        check_component_ref(
            component_type,
            component,
            id,
            "ownership_consumer",
            &mut holds,
            &mut targeted_holds,
            ctx,
        )?;

        if item.get("verified").and_then(Value::as_bool) != Some(true) {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Node(id),
                format!("ownership_unverified_consumer:{id}"),
            );
        }

        let consumer_fp = if let Some(fp_val) = item.get("fingerprint").filter(|v| !v.is_null()) {
            let fp = fp_val
                .as_str()
                .with_context(|| format!("invalid fingerprint for consumer {id}"))?;
            ensure!(valid_sha256(fp), "invalid fingerprint for consumer {id}");
            Some(fp)
        } else {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Node(id),
                format!("ownership_missing_consumer_fingerprint:{id}"),
            );
            None
        };

        match item.get("consumes").filter(|v| !v.is_null()) {
            Some(v) => {
                let arr = v
                    .as_array()
                    .with_context(|| format!("consumes must be an array for consumer {id}"))?;
                if arr.is_empty() {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Global,
                        format!("ownership_missing_dependencies:{id}"),
                    );
                }
                for target in arr {
                    let target_id = target
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .with_context(|| format!("invalid consumes entry for consumer {id}"))?;
                    consumer_edges.push((id, target_id, consumer_fp));
                }
            }
            None => {
                record_hold(
                    &mut holds,
                    &mut targeted_holds,
                    HoldTarget::Global,
                    format!("ownership_missing_dependencies:{id}"),
                );
            }
        }
    }

    for (from, to, consumer_fp) in consumer_edges {
        if !all_nodes.contains(to) {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Global,
                format!("ownership_unknown_dependency:{from}->{to}"),
            );
        } else {
            adj.entry(from).or_default().push(to);
            consumer_targets.entry(from).or_default().push(to);
            if let (Some(cfp), Some(Some(ofp))) = (consumer_fp, owner_fps.get(to)) {
                if cfp != *ofp {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Node(from),
                        format!("ownership_stale_consumer_fingerprint:{from}"),
                    );
                }
            }
        }
    }

    let mut dependency_count = 0usize;
    let mut linked_pairs: HashSet<(&str, &str)> = HashSet::new();
    match og.get("dependencies").filter(|v| !v.is_null()) {
        None => {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Global,
                "ownership_missing_dependencies:graph",
            );
        }
        Some(deps_val) => {
            let deps = deps_val
                .as_array()
                .context("ownership_graph.dependencies must be an array")?;
            dependency_count = deps.len();
            for edge in deps {
                let obj = edge
                    .as_object()
                    .context("ownership_graph dependency entry must be an object")?;
                for k in obj.keys() {
                    ensure!(
                        matches!(k.as_str(), "from" | "to" | "kind"),
                        "unsupported field {k} in ownership_graph.dependency"
                    );
                }
                let from = non_empty_str(edge, "from", "ownership_graph.dependency")?;
                let to = non_empty_str(edge, "to", "ownership_graph.dependency")?;
                let kind_valid = match edge.get("kind").filter(|v| !v.is_null()) {
                    Some(kind_val) => {
                        let kind = kind_val
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .context("invalid kind in ownership_graph.dependency")?;
                        ensure!(
                            matches!(kind, "workflow" | "action" | "consumer" | "return"),
                            "invalid dependency kind {kind}"
                        );
                        true
                    }
                    None => {
                        record_hold(
                            &mut holds,
                            &mut targeted_holds,
                            HoldTarget::Global,
                            format!("ownership_incomplete_dependency:{from}->{to}"),
                        );
                        false
                    }
                };
                if !all_nodes.contains(from) {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Global,
                        format!("ownership_unknown_node:{from}"),
                    );
                }
                if !all_nodes.contains(to) {
                    record_hold(
                        &mut holds,
                        &mut targeted_holds,
                        HoldTarget::Global,
                        format!("ownership_unknown_node:{to}"),
                    );
                }
                if all_nodes.contains(from) && all_nodes.contains(to) {
                    adj.entry(from).or_default().push(to);
                    linked_pairs.insert((from, to));
                    if kind_valid {
                        reverse_deps.entry(to).or_default().push(from);
                    }
                }
            }
        }
    }

    for (action_id, wf_id) in action_links {
        if !linked_pairs.contains(&(wf_id, action_id))
            && !linked_pairs.contains(&(action_id, wf_id))
        {
            record_hold(
                &mut holds,
                &mut targeted_holds,
                HoldTarget::Node(action_id),
                format!("ownership_missing_dependency:{action_id}"),
            );
        }
    }

    let mut visit_state = HashMap::new();
    for &node in &all_nodes {
        if !visit_state.contains_key(node) {
            dfs_cycle(node, &adj, &mut visit_state)?;
        }
    }

    let mut global_holds = BTreeSet::new();
    let mut workflow_holds: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut node_holds: HashSet<&str> = HashSet::new();
    for (target, hold) in targeted_holds {
        if let HoldTarget::Node(node_id) = target {
            node_holds.insert(node_id);
        }
        match resolve_affected_workflows(
            target,
            ctx.declared_workflows,
            &owner_to_wf,
            &consumer_targets,
            &reverse_deps,
        ) {
            None => {
                global_holds.insert(hold);
            }
            Some(wfs) => {
                for wf in wfs {
                    workflow_holds
                        .entry(wf.to_owned())
                        .or_default()
                        .insert(hold.clone());
                }
            }
        }
    }

    let mut return_points_map: BTreeMap<&str, ReturnPointEntry> = BTreeMap::new();
    for (owner_id, wf_id, owner_verified, sanitized_ref) in owner_candidates {
        let applicable = owner_verified
            && !duplicate_owners.contains(owner_id)
            && !node_holds.contains(owner_id)
            && wf_id.is_some();
        let entry = ReturnPointEntry {
            owner_id: owner_id.to_owned(),
            workflow_id: wf_id.map(str::to_owned),
            reference: if applicable { sanitized_ref } else { None },
        };
        return_points_map
            .entry(owner_id)
            .and_modify(|existing| {
                existing.reference = None;
                if existing.workflow_id != entry.workflow_id {
                    existing.workflow_id = None;
                }
            })
            .or_insert(entry);
    }

    Ok(OwnershipGraphSummary {
        owner_count: raw_owners.len(),
        consumer_count: raw_consumers.len(),
        dependency_count,
        holds,
        global_holds,
        workflow_holds,
        return_points: return_points_map.into_values().collect(),
    })
}

pub fn check_manifest(manifest: &Value, inventory: &Value) -> Result<Value> {
    ensure!(
        manifest.is_object(),
        "installation manifest must be an object"
    );
    reject_secrets_and_paths(manifest)?;

    let capabilities = inventory
        .get("capabilities")
        .and_then(Value::as_array)
        .context("canonical capability inventory missing")?;
    let mut canonical_workflows = BTreeMap::new();
    for cap in capabilities {
        if cap.get("owner").and_then(Value::as_str) != Some("web") {
            if let Some(key) = cap.get("key").and_then(Value::as_str) {
                canonical_workflows.insert(key, cap);
            }
        }
    }
    ensure!(
        !canonical_workflows.is_empty(),
        "canonical workflow inventory is empty"
    );

    ensure!(
        manifest.get("schema").and_then(Value::as_str) == Some("monarr.installation.v1"),
        "unsupported installation manifest schema"
    );
    ensure!(
        manifest.get("redacted").and_then(Value::as_bool) == Some(true),
        "installation manifest must be explicitly redacted"
    );

    let instance_id = non_empty_str(manifest, "instance_id", "manifest")?;
    ensure!(
        !instance_id.contains('*')
            && !instance_id.contains(',')
            && !instance_id.chars().any(char::is_whitespace),
        "ambiguous or invalid instance_id"
    );
    if let Some(instances) = manifest.get("instances").filter(|v| !v.is_null()) {
        let list = instances
            .as_array()
            .context("instances must be an array when present")?;
        ensure!(
            list.len() == 1 && list[0].as_str() == Some(instance_id),
            "ambiguous instances list"
        );
    }

    let build = manifest
        .get("build")
        .filter(|v| v.is_object())
        .context("missing build section")?;
    let revision = non_empty_str(build, "revision", "build")?;
    let profile = non_empty_str(build, "profile", "build")?;
    let _schema_version = non_empty_str(build, "schema_version", "build")?;
    let lock_sha = non_empty_str(build, "lock_sha256", "build")?;
    ensure!(valid_sha256(lock_sha), "invalid build.lock_sha256");
    let image_digest = non_empty_str(build, "image_digest", "build")?;
    ensure!(valid_digest(image_digest), "invalid build.image_digest");
    check_instance_and_revision(build, instance_id, revision, "build")?;

    let raw_features = build
        .get("features")
        .and_then(Value::as_array)
        .context("missing build.features")?;
    ensure!(!raw_features.is_empty(), "build.features cannot be empty");
    let mut features = HashSet::new();
    for feat in raw_features {
        let name = feat
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("invalid feature name in build.features")?;
        ensure!(
            features.insert(name),
            "duplicate feature {name} in build.features"
        );
    }

    let ui = manifest
        .get("ui")
        .filter(|v| v.is_object())
        .context("missing ui section")?;
    check_instance_and_revision(ui, instance_id, revision, "ui")?;
    ensure!(
        valid_sha256(non_empty_str(ui, "lock_sha256", "ui")?),
        "invalid ui.lock_sha256"
    );
    let ui_bundle_sha256 = non_empty_str(ui, "bundle_sha256", "ui")?;
    ensure!(valid_sha256(ui_bundle_sha256), "invalid ui.bundle_sha256");
    let mut ui_bundle_mismatch = true;
    if let Some(assets) = ui.get("assets").filter(|v| !v.is_null()) {
        let map = assets.as_object().context("ui.assets must be an object")?;
        let mut sorted_assets = BTreeMap::new();
        for (asset, digest) in map {
            ensure!(!asset.trim().is_empty(), "empty ui asset name");
            let hash = digest
                .as_str()
                .with_context(|| format!("missing digest for ui asset {asset}"))?;
            ensure!(valid_sha256(hash), "invalid digest for ui asset {asset}");
            sorted_assets.insert(asset.as_str(), hash);
        }
        if !sorted_assets.is_empty() {
            let mut hasher = Sha256::new();
            for (asset, hash) in sorted_assets {
                hasher.update(asset.as_bytes());
                hasher.update(b":");
                hasher.update(hash.as_bytes());
                hasher.update(b"\n");
            }
            let computed = format!("{:x}", hasher.finalize());
            ui_bundle_mismatch = computed.as_str() != ui_bundle_sha256;
        }
    }
    let ui_verified = require_bool(ui, "verified", "ui")?;

    let raw_modules = manifest
        .get("modules")
        .and_then(Value::as_array)
        .context("missing modules array")?;
    ensure!(!raw_modules.is_empty(), "modules array cannot be empty");
    let mut modules = HashMap::new();
    for item in raw_modules {
        ensure!(item.is_object(), "module entry must be an object");
        let name = non_empty_str(item, "name", "module")?;
        check_instance_and_revision(item, instance_id, revision, name)?;
        let enabled = require_bool(item, "enabled", name)?;
        let verified = require_bool(item, "verified", name)?;
        let feature = non_empty_str(item, "feature", name)?;
        if enabled {
            ensure!(
                features.contains(feature),
                "enabled module {name} requires compiled feature {feature}"
            );
            let _version = non_empty_str(item, "version", name)?;
            let _account = non_empty_str(item, "account", name)?;
        }
        ensure!(
            modules
                .insert(name, ModuleState { enabled, verified })
                .is_none(),
            "duplicate module {name}"
        );
    }

    let raw_helpers = manifest
        .get("helpers")
        .and_then(Value::as_array)
        .context("missing helpers array")?;
    let mut helpers = HashMap::new();
    for item in raw_helpers {
        ensure!(item.is_object(), "helper entry must be an object");
        let name = non_empty_str(item, "name", "helper")?;
        check_instance_and_revision(item, instance_id, revision, name)?;
        let enabled = require_bool(item, "enabled", name)?;
        let verified = require_bool(item, "verified", name)?;
        if enabled {
            let _version = non_empty_str(item, "version", name)?;
            let sha = non_empty_str(item, "sha256", name)?;
            ensure!(valid_sha256(sha), "invalid sha256 for helper {name}");
        }
        ensure!(
            helpers
                .insert(name, HelperState { enabled, verified })
                .is_none(),
            "duplicate helper {name}"
        );
    }

    let mut installation_holds = BTreeSet::new();
    let raw_mounts = manifest
        .get("mounts")
        .and_then(Value::as_array)
        .context("missing mounts array")?;
    ensure!(!raw_mounts.is_empty(), "mounts array cannot be empty");
    let mut mounts = HashMap::new();
    for item in raw_mounts {
        ensure!(item.is_object(), "mount entry must be an object");
        let role = non_empty_str(item, "role", "mount")?;
        check_instance_and_revision(item, instance_id, revision, role)?;
        let fs_type = non_empty_str(item, "fs_type", role)?;
        let _ownership = non_empty_str(item, "ownership", role)?;
        let verified = require_bool(item, "verified", role)?;
        ensure!(
            mounts.insert(role, verified).is_none(),
            "duplicate mount role {role}"
        );
        if !verified {
            installation_holds.insert(format!("unverified_mount:{role}"));
        }
        if role == "sqlite_db" && matches!(fs_type, "nfs" | "nfs4" | "smb" | "cifs" | "sshfs") {
            installation_holds.insert("sqlite_on_network_share".to_owned());
        }
    }

    match manifest.get("budgets").filter(|v| !v.is_null()) {
        None => {
            installation_holds.insert("missing_budget:all".to_owned());
        }
        Some(budgets) => {
            ensure!(budgets.is_object(), "budgets must be an object");
            for key in [
                "max_interruption_seconds",
                "max_memory_mb",
                "max_scratch_mb",
                "max_concurrent_jobs",
            ] {
                let valid = budgets
                    .get(key)
                    .and_then(Value::as_u64)
                    .is_some_and(|v| v > 0);
                if !valid {
                    installation_holds.insert(format!("missing_budget:{key}"));
                }
            }
            if budgets
                .get("max_data_loss_seconds")
                .and_then(Value::as_u64)
                .is_none()
            {
                installation_holds.insert("missing_budget:max_data_loss_seconds".to_owned());
            }
        }
    }

    let raw_workflows = manifest
        .get("required_workflows")
        .and_then(Value::as_array)
        .context("missing required_workflows array")?;
    ensure!(
        !raw_workflows.is_empty(),
        "required_workflows cannot be empty"
    );
    let mut seen_workflows = HashSet::new();
    let mut declared_workflows: HashMap<&str, Option<&str>> = HashMap::new();
    let mut pending_workflows = Vec::new();
    let mut any_hold = !installation_holds.is_empty();

    for wf in raw_workflows {
        ensure!(wf.is_object(), "workflow entry must be an object");
        let id = non_empty_str(wf, "id", "required_workflow")?;
        ensure!(
            seen_workflows.insert(id),
            "duplicate required workflow {id}"
        );
        let canonical = canonical_workflows
            .get(id)
            .with_context(|| format!("unknown workflow id {id}"))?;
        check_instance_and_revision(wf, instance_id, revision, id)?;

        let ownership = non_empty_str(wf, "ownership", id)?;
        ensure!(
            matches!(ownership, "native" | "adapter" | "retained"),
            "invalid ownership {ownership} for {id}"
        );
        let fallback_policy = non_empty_str(wf, "fallback_policy", id)?;
        ensure!(
            matches!(
                fallback_policy,
                "none" | "hold" | "explicit_adapter" | "retained_dependency"
            ),
            "invalid fallback_policy {fallback_policy} for {id}"
        );
        ensure!(
            !(ownership == "native"
                && matches!(fallback_policy, "explicit_adapter" | "retained_dependency")),
            "native ownership for {id} cannot use fallback_policy {fallback_policy}"
        );

        let verified = require_bool(wf, "verified", id)?;
        let requires_ui = wf
            .get("requires_ui")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut holds: BTreeSet<String> = installation_holds.clone();
        let mut wf_fingerprint = None;
        if let Some(fp_val) = wf.get("fingerprint").filter(|v| !v.is_null()) {
            let fp = fp_val
                .as_str()
                .with_context(|| format!("invalid fingerprint for {id}"))?;
            ensure!(valid_sha256(fp), "invalid fingerprint for {id}");
            let canonical_fp = canonical
                .get("fingerprint")
                .and_then(Value::as_str)
                .filter(|s| valid_sha256(s))
                .with_context(|| format!("canonical fingerprint missing for {id}"))?;
            if fp != canonical_fp {
                holds.insert("stale_workflow_fingerprint".to_owned());
            }
            wf_fingerprint = Some(fp);
        }
        declared_workflows.insert(id, wf_fingerprint);
        if !verified {
            holds.insert("unverified_workflow".to_owned());
        }
        if requires_ui && !ui_verified {
            holds.insert("unverified_ui".to_owned());
        }
        if requires_ui && ui_bundle_mismatch {
            holds.insert("stale_ui_bundle".to_owned());
        }

        if let Some(deps) = wf.get("depends_on_modules").filter(|v| !v.is_null()) {
            for dep in deps
                .as_array()
                .with_context(|| format!("depends_on_modules must be an array for {id}"))?
            {
                let mod_name = dep
                    .as_str()
                    .with_context(|| format!("invalid module dependency for {id}"))?;
                let state = modules
                    .get(mod_name)
                    .with_context(|| format!("unknown module id {mod_name} in {id}"))?;
                if !state.enabled {
                    holds.insert(format!("disabled_module:{mod_name}"));
                } else if !state.verified {
                    holds.insert(format!("unverified_module:{mod_name}"));
                }
            }
        }

        if let Some(deps) = wf.get("depends_on_helpers").filter(|v| !v.is_null()) {
            for dep in deps
                .as_array()
                .with_context(|| format!("depends_on_helpers must be an array for {id}"))?
            {
                let helper_name = dep
                    .as_str()
                    .with_context(|| format!("invalid helper dependency for {id}"))?;
                let state = helpers
                    .get(helper_name)
                    .with_context(|| format!("unknown helper id {helper_name} in {id}"))?;
                if !state.enabled {
                    holds.insert(format!("disabled_helper:{helper_name}"));
                } else if !state.verified {
                    holds.insert(format!("unverified_helper:{helper_name}"));
                }
            }
        }

        pending_workflows.push(PendingWorkflow {
            id,
            canonical_disposition: canonical["disposition"].clone(),
            ownership,
            fallback_policy,
            holds,
        });
    }

    let ownership_graph_summary =
        if let Some(og) = manifest.get("ownership_graph").filter(|v| !v.is_null()) {
            let ctx = OwnershipGraphContext {
                instance_id,
                revision,
                ui_verified,
                ui_bundle_mismatch,
                modules: &modules,
                helpers: &helpers,
                mounts: &mounts,
                canonical_workflows: &canonical_workflows,
                declared_workflows: &declared_workflows,
            };
            let summary = validate_ownership_graph(og, &ctx)?;
            installation_holds.extend(summary.holds.iter().cloned());
            if !summary.holds.is_empty() {
                any_hold = true;
            }
            Some(summary)
        } else {
            None
        };

    let mut workflows_out = Vec::with_capacity(pending_workflows.len());
    let mut blocked_workflows = BTreeSet::new();
    for mut pw in pending_workflows {
        if let Some(summary) = &ownership_graph_summary {
            pw.holds.extend(summary.global_holds.iter().cloned());
            if let Some(wf_holds) = summary.workflow_holds.get(pw.id) {
                pw.holds.extend(wf_holds.iter().cloned());
            }
        }
        let status = if pw.holds.is_empty() {
            "ready"
        } else {
            any_hold = true;
            blocked_workflows.insert(pw.id);
            "held"
        };
        workflows_out.push(json!({
            "id": pw.id,
            "canonical_disposition": pw.canonical_disposition,
            "ownership": pw.ownership,
            "fallback_policy": pw.fallback_policy,
            "status": status,
            "holds": pw.holds.into_iter().collect::<Vec<_>>(),
        }));
    }

    let decision_action = if ownership_graph_summary.is_some() && !any_hold {
        "shadow_only"
    } else {
        "retain"
    };
    let return_points_out: Vec<Value> = ownership_graph_summary
        .as_ref()
        .map(|summary| {
            summary
                .return_points
                .iter()
                .map(|rp| {
                    json!({
                        "owner_id": rp.owner_id,
                        "workflow_id": rp.workflow_id,
                        "reference": rp.reference,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out = json!({
        "schema": "monarr.installation_check.v1",
        "evidence_intake_only": true,
        "qualification_claim": false,
        "ownership_evidence_present": ownership_graph_summary.is_some(),
        "instance_id": instance_id,
        "revision": revision,
        "profile": profile,
        "safety_hold": any_hold,
        "installation_holds": installation_holds.into_iter().collect::<Vec<_>>(),
        "workflows": workflows_out,
        "local_decision": {
            "action": decision_action,
            "live_switch_authorized": false,
            "retirement_authorized": false,
            "references_source": "declared_inputs",
            "boot_proof": false,
            "live_actions_or_proposals": false,
            "blocked_workflows": blocked_workflows.into_iter().collect::<Vec<_>>(),
            "return_points": return_points_out,
        },
    });
    if let Some(summary) = ownership_graph_summary {
        let graph_status = if summary.holds.is_empty() {
            "ready"
        } else {
            "held"
        };
        out["ownership_graph"] = json!({
            "strict": true,
            "owner_count": summary.owner_count,
            "consumer_count": summary.consumer_count,
            "dependency_count": summary.dependency_count,
            "status": graph_status,
            "holds": summary.holds.into_iter().collect::<Vec<_>>(),
        });
    }
    Ok(out)
}

pub fn evaluate_at(root: &Path, manifest_path: &Path) -> Result<Value> {
    let root = root.canonicalize()?;
    let file = manifest_path.canonicalize()?;
    ensure!(
        !file.starts_with(&root) && file.is_file(),
        "installation manifest must be a regular file outside the checkout"
    );
    let manifest = report(&file)?;
    let inventory = coverage::evaluate_at(&root, true, false, None)?;
    check_manifest(&manifest, &inventory)
}

pub fn evaluate(manifest_path: &Path) -> Result<Value> {
    let root = std::env::current_dir()?;
    evaluate_at(&root, manifest_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sample_inventory() -> Value {
        json!({
            "capabilities": [
                {"key": "sonarr.v3.get", "owner": "web", "disposition": "native"},
                {"key": "sonarr.monitor", "owner": "media", "disposition": "native"},
                {"key": "sabnzbd.native", "owner": "usenet", "disposition": "native"},
                {"key": "runtime.helpers", "owner": "runtime", "disposition": "retained"}
            ]
        })
    }

    fn sample_manifest() -> Value {
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let h3 = "c".repeat(64);
        let asset_a = "1".repeat(64);
        let asset_z = "2".repeat(64);
        let mut hasher = Sha256::new();
        hasher.update(format!("a.wasm:{asset_a}\nz.js:{asset_z}\n").as_bytes());
        let bundle_sha = format!("{:x}", hasher.finalize());
        json!({
            "schema": "monarr.installation.v1",
            "redacted": true,
            "instance_id": "inst-redacted-01",
            "build": {
                "revision": "rev-001",
                "profile": "full",
                "features": ["media-tv", "usenet", "web"],
                "lock_sha256": h1,
                "image_digest": format!("sha256:{h2}"),
                "schema_version": "17"
            },
            "ui": {
                "lock_sha256": h3,
                "bundle_sha256": bundle_sha,
                "assets": {
                    "a.wasm": asset_a,
                    "z.js": asset_z
                },
                "verified": true
            },
            "modules": [
                {
                    "name": "media-tv",
                    "feature": "media-tv",
                    "enabled": true,
                    "version": "0.1.0",
                    "account": "svc_monarr",
                    "verified": true
                },
                {
                    "name": "usenet",
                    "feature": "usenet",
                    "enabled": true,
                    "version": "0.1.0",
                    "account": "svc_usenet",
                    "verified": true
                }
            ],
            "helpers": [
                {
                    "name": "par2",
                    "enabled": true,
                    "version": "0.8.1",
                    "sha256": h1,
                    "verified": true
                }
            ],
            "mounts": [
                {"role": "config", "fs_type": "ext4", "ownership": "svc_monarr", "verified": true},
                {"role": "sqlite_db", "fs_type": "ext4", "ownership": "svc_monarr", "verified": true}
            ],
            "budgets": {
                "max_interruption_seconds": 30,
                "max_data_loss_seconds": 0,
                "max_memory_mb": 2048,
                "max_scratch_mb": 10240,
                "max_concurrent_jobs": 4
            },
            "required_workflows": [
                {
                    "id": "sonarr.monitor",
                    "ownership": "native",
                    "fallback_policy": "none",
                    "depends_on_modules": ["media-tv"],
                    "depends_on_helpers": [],
                    "requires_ui": true,
                    "verified": true
                },
                {
                    "id": "sabnzbd.native",
                    "ownership": "native",
                    "fallback_policy": "hold",
                    "depends_on_modules": ["usenet"],
                    "depends_on_helpers": ["par2"],
                    "requires_ui": false,
                    "verified": true
                }
            ]
        })
    }

    #[test]
    fn redacted_manifest_verifies_workflows_and_isolates_disabled_helper_holds() -> Result<()> {
        let inventory = sample_inventory();
        let ok = check_manifest(&sample_manifest(), &inventory)?;
        assert_eq!(ok["evidence_intake_only"], true);
        assert_eq!(ok["qualification_claim"], false);
        assert_eq!(ok["safety_hold"], false);
        assert_eq!(ok["workflows"][0]["status"], "ready");
        assert_eq!(ok["workflows"][1]["status"], "ready");

        let mut disabled_helper = sample_manifest();
        disabled_helper["helpers"][0]["enabled"] = json!(false);
        let held = check_manifest(&disabled_helper, &inventory)?;
        assert_eq!(held["safety_hold"], true);
        assert_eq!(held["workflows"][0]["status"], "ready");
        assert_eq!(held["workflows"][1]["status"], "held");
        assert_eq!(
            held["workflows"][1]["holds"],
            json!(["disabled_helper:par2"])
        );
        Ok(())
    }

    #[test]
    fn missing_budgets_and_unverified_components_trigger_safety_holds() -> Result<()> {
        let inventory = sample_inventory();

        let mut no_budgets = sample_manifest();
        no_budgets.as_object_mut().unwrap().remove("budgets");
        let res = check_manifest(&no_budgets, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(res["installation_holds"], json!(["missing_budget:all"]));
        assert_eq!(res["workflows"][0]["status"], "held");

        let mut nfs_sqlite = sample_manifest();
        nfs_sqlite["mounts"][1]["fs_type"] = json!("nfs");
        nfs_sqlite["ui"]["verified"] = json!(false);
        let res = check_manifest(&nfs_sqlite, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(res["workflows"][0]["status"], "held");
        assert_eq!(
            res["workflows"][0]["holds"],
            json!(["sqlite_on_network_share", "unverified_ui"])
        );
        assert_eq!(
            res["workflows"][1]["holds"],
            json!(["sqlite_on_network_share"])
        );
        Ok(())
    }

    #[test]
    fn rejects_secrets_paths_ambiguous_instances_mixed_revisions_and_unknown_ids() {
        let inventory = sample_inventory();

        let mut secret_key = sample_manifest();
        secret_key["api_key"] = json!("redacted");
        assert!(check_manifest(&secret_key, &inventory).is_err());

        let mut secret_val = sample_manifest();
        secret_val["build"]["note"] = json!("Bearer abcdef");
        assert!(check_manifest(&secret_val, &inventory).is_err());

        let mut fs_path = sample_manifest();
        fs_path["mounts"][0]["label"] = json!("/mnt/media");
        assert!(check_manifest(&fs_path, &inventory).is_err());

        let mut ambiguous_instances = sample_manifest();
        ambiguous_instances["instances"] = json!(["inst-redacted-01", "inst-redacted-02"]);
        assert!(check_manifest(&ambiguous_instances, &inventory).is_err());

        let mut mixed_rev = sample_manifest();
        mixed_rev["helpers"][0]["revision"] = json!("rev-other");
        assert!(check_manifest(&mixed_rev, &inventory).is_err());

        let mut unknown_wf = sample_manifest();
        unknown_wf["required_workflows"][0]["id"] = json!("unknown.workflow");
        assert!(check_manifest(&unknown_wf, &inventory).is_err());

        let mut unknown_helper = sample_manifest();
        unknown_helper["required_workflows"][0]["depends_on_helpers"] = json!(["missing_tool"]);
        assert!(check_manifest(&unknown_helper, &inventory).is_err());

        let mut silent_fallback = sample_manifest();
        silent_fallback["required_workflows"][0]["fallback_policy"] = json!("silent");
        assert!(check_manifest(&silent_fallback, &inventory).is_err());

        let mut native_with_adapter = sample_manifest();
        native_with_adapter["required_workflows"][0]["fallback_policy"] = json!("explicit_adapter");
        assert!(check_manifest(&native_with_adapter, &inventory).is_err());
    }

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn evaluate_uses_canonical_workflows_csv_and_rejects_unknown_id() -> Result<()> {
        let root = repo_root();
        let dir = tempfile::tempdir()?;
        let manifest_path = dir.path().join("installation.json");
        fs::write(&manifest_path, serde_json::to_vec(&sample_manifest())?)?;
        let out = evaluate_at(&root, &manifest_path)?;
        assert_eq!(out["schema"], "monarr.installation_check.v1");
        assert_eq!(out["safety_hold"], false);
        assert_eq!(out["workflows"][0]["id"], "sonarr.monitor");
        assert_eq!(out["workflows"][0]["canonical_disposition"], "native");
        assert_eq!(out["workflows"][1]["id"], "sabnzbd.native");
        assert_eq!(out["workflows"][1]["canonical_disposition"], "native");

        let mut bad = sample_manifest();
        bad["required_workflows"][0]["id"] = json!("nonexistent.canonical.workflow");
        fs::write(&manifest_path, serde_json::to_vec(&bad)?)?;
        assert!(evaluate_at(&root, &manifest_path).is_err());

        let in_tree = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(evaluate_at(&root, &in_tree).is_err());
        Ok(())
    }

    #[test]
    fn workflow_fingerprint_matching_and_stale_holds_only_affected_workflow() -> Result<()> {
        let fp_sonarr = "e".repeat(64);
        let fp_sab = "f".repeat(64);
        let fp_stale = "0".repeat(64);
        let inventory = json!({
            "capabilities": [
                {"key": "sonarr.v3.get", "owner": "web", "disposition": "native", "fingerprint": "1".repeat(64)},
                {"key": "sonarr.monitor", "owner": "media", "disposition": "native", "fingerprint": fp_sonarr},
                {"key": "sabnzbd.native", "owner": "usenet", "disposition": "native", "fingerprint": fp_sab}
            ]
        });

        let mut matching = sample_manifest();
        matching["required_workflows"][0]["fingerprint"] = json!(fp_sonarr);
        matching["required_workflows"][1]["fingerprint"] = json!(fp_sab);
        let ok = check_manifest(&matching, &inventory)?;
        assert_eq!(ok["safety_hold"], false);
        assert_eq!(ok["workflows"][0]["status"], "ready");
        assert_eq!(ok["workflows"][1]["status"], "ready");

        let mut stale = matching.clone();
        stale["required_workflows"][0]["fingerprint"] = json!(fp_stale);
        let held = check_manifest(&stale, &inventory)?;
        assert_eq!(held["safety_hold"], true);
        assert_eq!(held["installation_holds"], json!([]));
        assert_eq!(held["workflows"][0]["id"], "sonarr.monitor");
        assert_eq!(held["workflows"][0]["status"], "held");
        assert_eq!(
            held["workflows"][0]["holds"],
            json!(["stale_workflow_fingerprint"])
        );
        assert_eq!(held["workflows"][1]["id"], "sabnzbd.native");
        assert_eq!(held["workflows"][1]["status"], "ready");
        assert_eq!(held["workflows"][1]["holds"], json!([]));

        let mut invalid_hex = matching.clone();
        invalid_hex["required_workflows"][0]["fingerprint"] = json!("not-a-sha256");
        assert!(check_manifest(&invalid_hex, &inventory).is_err());

        let mut invalid_type = matching;
        invalid_type["required_workflows"][0]["fingerprint"] = json!(42);
        assert!(check_manifest(&invalid_type, &inventory).is_err());
        Ok(())
    }

    #[test]
    fn ui_assets_bundle_cross_check_scopes_invalidation_to_ui_workflows() -> Result<()> {
        let inventory = sample_inventory();
        let asset_a = "1".repeat(64);
        let asset_z = "2".repeat(64);
        let mut hasher = Sha256::new();
        hasher.update(format!("a.wasm:{asset_a}\nz.js:{asset_z}\n").as_bytes());
        let expected_bundle = format!("{:x}", hasher.finalize());

        let mut consistent = sample_manifest();
        consistent["ui"]["assets"] = json!({
            "z.js": asset_z,
            "a.wasm": asset_a
        });
        consistent["ui"]["bundle_sha256"] = json!(expected_bundle);
        let ok = check_manifest(&consistent, &inventory)?;
        assert_eq!(ok["safety_hold"], false);
        assert_eq!(ok["workflows"][0]["status"], "ready");
        assert_eq!(ok["workflows"][1]["status"], "ready");

        let mut mismatched = consistent.clone();
        mismatched["ui"]["assets"]["z.js"] = json!("3".repeat(64));
        let held = check_manifest(&mismatched, &inventory)?;
        assert_eq!(held["safety_hold"], true);
        assert_eq!(held["installation_holds"], json!([]));
        assert_eq!(held["workflows"][0]["id"], "sonarr.monitor");
        assert_eq!(held["workflows"][0]["status"], "held");
        assert_eq!(held["workflows"][0]["holds"], json!(["stale_ui_bundle"]));
        assert_eq!(held["workflows"][1]["id"], "sabnzbd.native");
        assert_eq!(held["workflows"][1]["status"], "ready");
        assert_eq!(held["workflows"][1]["holds"], json!([]));

        let mut empty_assets = consistent.clone();
        empty_assets["ui"]["assets"] = json!({});
        empty_assets["ui"]["bundle_sha256"] = json!("d".repeat(64));
        let held_empty = check_manifest(&empty_assets, &inventory)?;
        assert_eq!(held_empty["safety_hold"], true);
        assert_eq!(held_empty["installation_holds"], json!([]));
        assert_eq!(held_empty["workflows"][0]["id"], "sonarr.monitor");
        assert_eq!(held_empty["workflows"][0]["status"], "held");
        assert_eq!(
            held_empty["workflows"][0]["holds"],
            json!(["stale_ui_bundle"])
        );
        assert_eq!(held_empty["workflows"][1]["id"], "sabnzbd.native");
        assert_eq!(held_empty["workflows"][1]["status"], "ready");
        assert_eq!(held_empty["workflows"][1]["holds"], json!([]));

        let mut missing_assets = consistent.clone();
        missing_assets["ui"]
            .as_object_mut()
            .unwrap()
            .remove("assets");
        missing_assets["ui"]["bundle_sha256"] = json!("d".repeat(64));
        let held_missing = check_manifest(&missing_assets, &inventory)?;
        assert_eq!(held_missing["safety_hold"], true);
        assert_eq!(held_missing["installation_holds"], json!([]));
        assert_eq!(held_missing["workflows"][0]["id"], "sonarr.monitor");
        assert_eq!(held_missing["workflows"][0]["status"], "held");
        assert_eq!(
            held_missing["workflows"][0]["holds"],
            json!(["stale_ui_bundle"])
        );
        assert_eq!(held_missing["workflows"][1]["id"], "sabnzbd.native");
        assert_eq!(held_missing["workflows"][1]["status"], "ready");
        assert_eq!(held_missing["workflows"][1]["holds"], json!([]));

        let mut non_ui_only = missing_assets;
        non_ui_only["required_workflows"] = json!([non_ui_only["required_workflows"][1].clone()]);
        let ready_non_ui = check_manifest(&non_ui_only, &inventory)?;
        assert_eq!(ready_non_ui["safety_hold"], false);
        assert_eq!(ready_non_ui["workflows"][0]["id"], "sabnzbd.native");
        assert_eq!(ready_non_ui["workflows"][0]["status"], "ready");
        assert_eq!(ready_non_ui["workflows"][0]["holds"], json!([]));

        let mut invalid_assets = consistent;
        invalid_assets["ui"]["assets"] = json!(["a.wasm"]);
        assert!(check_manifest(&invalid_assets, &inventory).is_err());
        Ok(())
    }

    fn sample_graph_inventory_and_manifest() -> (Value, Value) {
        let fp_sonarr = "e".repeat(64);
        let fp_sab = "f".repeat(64);
        let inventory = json!({
            "capabilities": [
                {"key": "sonarr.v3.get", "owner": "web", "disposition": "native", "fingerprint": "1".repeat(64)},
                {"key": "sonarr.monitor", "owner": "media", "disposition": "native", "fingerprint": fp_sonarr},
                {"key": "sabnzbd.native", "owner": "usenet", "disposition": "native", "fingerprint": fp_sab}
            ]
        });
        let mut manifest = sample_manifest();
        manifest["required_workflows"][0]["fingerprint"] = json!(fp_sonarr);
        manifest["required_workflows"][1]["fingerprint"] = json!(fp_sab);
        manifest["ownership_graph"] = json!({
            "strict": true,
            "owners": [
                {
                    "id": "sonarr.monitor",
                    "kind": "workflow",
                    "scope": "media",
                    "component_type": "module",
                    "component": "media-tv",
                    "return_point": "sonarr.monitor.return",
                    "fingerprint": fp_sonarr,
                    "verified": true
                },
                {
                    "id": "sabnzbd.native",
                    "kind": "workflow",
                    "scope": "usenet",
                    "component_type": "module",
                    "component": "usenet",
                    "return_point": "sabnzbd.native.return",
                    "fingerprint": fp_sab,
                    "verified": true
                },
                {
                    "id": "par2.repair",
                    "kind": "action",
                    "scope": "usenet",
                    "component_type": "helper",
                    "component": "par2",
                    "workflow_id": "sabnzbd.native",
                    "return_point": "sabnzbd.native.return",
                    "verified": true
                }
            ],
            "consumers": [
                {
                    "id": "consumer.media.v1",
                    "version": "1.0.0",
                    "component_type": "ui",
                    "component": "ui",
                    "consumes": ["sonarr.monitor"],
                    "fingerprint": fp_sonarr,
                    "verified": true
                }
            ],
            "dependencies": [
                {"from": "sabnzbd.native", "to": "par2.repair", "kind": "action"},
                {"from": "sonarr.monitor", "to": "sabnzbd.native", "kind": "workflow"}
            ]
        });
        (inventory, manifest)
    }

    #[test]
    fn ownership_graph_valid_synthetic_case_passes_and_preserves_intake_only() -> Result<()> {
        let (inventory, manifest) = sample_graph_inventory_and_manifest();
        let ok = check_manifest(&manifest, &inventory)?;
        assert_eq!(ok["evidence_intake_only"], true);
        assert_eq!(ok["qualification_claim"], false);
        assert_eq!(ok["safety_hold"], false);
        assert_eq!(ok["installation_holds"], json!([]));
        assert_eq!(ok["ownership_graph"]["strict"], true);
        assert_eq!(ok["ownership_graph"]["status"], "ready");
        assert_eq!(ok["ownership_graph"]["owner_count"], 3);
        assert_eq!(ok["ownership_graph"]["consumer_count"], 1);
        assert_eq!(ok["ownership_graph"]["dependency_count"], 2);
        assert_eq!(ok["ownership_graph"]["holds"], json!([]));
        assert_eq!(ok["workflows"][0]["status"], "ready");
        assert_eq!(ok["workflows"][1]["status"], "ready");
        let serialized = serde_json::to_string(&ok)?;
        assert!(!serialized.contains("svc_monarr"));
        assert!(!serialized.contains("svc_usenet"));
        Ok(())
    }

    #[test]
    fn ownership_graph_fail_closed_holds_for_missing_unknown_unverified_duplicate_and_stale(
    ) -> Result<()> {
        let (inventory, base) = sample_graph_inventory_and_manifest();

        let mut unknown_comp = base.clone();
        unknown_comp["ownership_graph"]["owners"][0]["component"] = json!("missing-mod");
        let res = check_manifest(&unknown_comp, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(res["ownership_graph"]["status"], "held");
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_unknown_component:sonarr.monitor"])
        );

        let mut unverified_owner = base.clone();
        unverified_owner["ownership_graph"]["owners"][0]["verified"] = json!(false);
        let res = check_manifest(&unverified_owner, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_unverified_owner:sonarr.monitor"])
        );

        let mut missing_return = base.clone();
        missing_return["ownership_graph"]["owners"][0]
            .as_object_mut()
            .unwrap()
            .remove("return_point");
        let res = check_manifest(&missing_return, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_missing_return_point:sonarr.monitor"])
        );

        let mut missing_owner_and_deps = base.clone();
        missing_owner_and_deps["ownership_graph"]["owners"] =
            json!([base["ownership_graph"]["owners"][0].clone()]);
        missing_owner_and_deps["ownership_graph"]
            .as_object_mut()
            .unwrap()
            .remove("dependencies");
        let res = check_manifest(&missing_owner_and_deps, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!([
                "ownership_missing_dependencies:graph",
                "ownership_missing_owner:sabnzbd.native"
            ])
        );

        let mut duplicate_owner = base.clone();
        let dup = duplicate_owner["ownership_graph"]["owners"][0].clone();
        duplicate_owner["ownership_graph"]["owners"]
            .as_array_mut()
            .unwrap()
            .push(dup);
        let res = check_manifest(&duplicate_owner, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_duplicate_owner:sonarr.monitor"])
        );

        let mut missing_version = base.clone();
        missing_version["ownership_graph"]["consumers"][0]
            .as_object_mut()
            .unwrap()
            .remove("version");
        let res = check_manifest(&missing_version, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_missing_consumer_version:consumer.media.v1"])
        );

        let mut stale_fp = base.clone();
        stale_fp["ownership_graph"]["owners"][0]["fingerprint"] = json!("0".repeat(64));
        let res = check_manifest(&stale_fp, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!([
                "ownership_stale_consumer_fingerprint:consumer.media.v1",
                "ownership_stale_fingerprint:sonarr.monitor"
            ])
        );

        let mut ui_unverified = base;
        ui_unverified["ui"]["verified"] = json!(false);
        let res = check_manifest(&ui_unverified, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(res["workflows"][0]["status"], "held");
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_consumer_unverified_component:consumer.media.v1"])
        );
        Ok(())
    }

    #[test]
    fn ownership_graph_isolated_stale_owner_and_consumer_fingerprints() -> Result<()> {
        let (inventory, base) = sample_graph_inventory_and_manifest();

        let mut stale_consumer = base.clone();
        stale_consumer["ownership_graph"]["consumers"][0]["fingerprint"] = json!("0".repeat(64));
        let res = check_manifest(&stale_consumer, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(res["ownership_graph"]["status"], "held");
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_stale_consumer_fingerprint:consumer.media.v1"])
        );

        let mut stale_owner_only = base;
        stale_owner_only["ownership_graph"]["owners"][0]["fingerprint"] = json!("0".repeat(64));
        stale_owner_only["ownership_graph"]["consumers"][0]["fingerprint"] = json!("0".repeat(64));
        let res = check_manifest(&stale_owner_only, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(res["ownership_graph"]["status"], "held");
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_stale_fingerprint:sonarr.monitor"])
        );
        Ok(())
    }

    #[test]
    fn ownership_graph_rejects_cycles_overrides_and_malformed_inputs() {
        let (inventory, base) = sample_graph_inventory_and_manifest();

        let mut cyclic = base.clone();
        cyclic["ownership_graph"]["dependencies"]
            .as_array_mut()
            .unwrap()
            .push(json!({"from": "par2.repair", "to": "sabnzbd.native", "kind": "return"}));
        assert!(check_manifest(&cyclic, &inventory).is_err());

        let mut override_attempt = base.clone();
        override_attempt["ownership_graph"]["override"] = json!(true);
        assert!(check_manifest(&override_attempt, &inventory).is_err());

        let mut cutover_attempt = base.clone();
        cutover_attempt["ownership_graph"]["authorize_cutover"] = json!(true);
        assert!(check_manifest(&cutover_attempt, &inventory).is_err());

        let mut non_strict = base.clone();
        non_strict["ownership_graph"]["strict"] = json!(false);
        assert!(check_manifest(&non_strict, &inventory).is_err());

        let mut bad_kind = base;
        bad_kind["ownership_graph"]["dependencies"][0]["kind"] = json!("bypass");
        assert!(check_manifest(&bad_kind, &inventory).is_err());
    }

    #[test]
    fn no_graph_manifest_marks_absent_ownership_evidence_intake_only() -> Result<()> {
        let out = check_manifest(&sample_manifest(), &sample_inventory())?;
        assert_eq!(out["evidence_intake_only"], true);
        assert_eq!(out["qualification_claim"], false);
        assert_eq!(out["ownership_evidence_present"], false);
        assert_eq!(out["safety_hold"], false);
        assert!(out.get("ownership_graph").is_none());
        assert_eq!(out["workflows"][0]["status"], "ready");
        assert_eq!(out["workflows"][1]["status"], "ready");
        Ok(())
    }

    #[test]
    fn ownership_graph_action_and_workflow_order_independent_and_missing_workflow_holds(
    ) -> Result<()> {
        let (inventory, base) = sample_graph_inventory_and_manifest();

        let res_wf_first = check_manifest(&base, &inventory)?;
        assert_eq!(res_wf_first["safety_hold"], false);
        assert_eq!(res_wf_first["ownership_graph"]["status"], "ready");

        let mut action_first = base.clone();
        let owners = action_first["ownership_graph"]["owners"]
            .as_array()
            .unwrap()
            .clone();
        action_first["ownership_graph"]["owners"] =
            json!([owners[2].clone(), owners[0].clone(), owners[1].clone()]);
        let res_action_first = check_manifest(&action_first, &inventory)?;
        assert_eq!(res_action_first["safety_hold"], false);
        assert_eq!(res_action_first["ownership_graph"]["status"], "ready");
        assert_eq!(res_action_first["ownership_graph"]["holds"], json!([]));

        let mut missing_wf_owner = base.clone();
        missing_wf_owner["ownership_graph"]["owners"] =
            json!([owners[0].clone(), owners[2].clone()]);
        let res_missing = check_manifest(&missing_wf_owner, &inventory)?;
        assert_eq!(res_missing["safety_hold"], true);
        assert_eq!(res_missing["ownership_graph"]["status"], "held");
        assert!(res_missing["ownership_graph"]["holds"]
            .as_array()
            .unwrap()
            .contains(&json!("ownership_missing_owner:sabnzbd.native")));
        assert_eq!(res_missing["workflows"][1]["status"], "held");

        let mut unknown_wf_link = base.clone();
        unknown_wf_link["ownership_graph"]["owners"][2]["workflow_id"] =
            json!("nonexistent.workflow");
        let res_unknown = check_manifest(&unknown_wf_link, &inventory)?;
        assert_eq!(res_unknown["safety_hold"], true);
        assert!(res_unknown["ownership_graph"]["holds"]
            .as_array()
            .unwrap()
            .contains(&json!("ownership_unknown_workflow:par2.repair")));

        let mut missing_wf_id = base.clone();
        missing_wf_id["ownership_graph"]["owners"][2]
            .as_object_mut()
            .unwrap()
            .remove("workflow_id");
        let res_missing_id = check_manifest(&missing_wf_id, &inventory)?;
        assert_eq!(res_missing_id["safety_hold"], true);
        assert!(res_missing_id["ownership_graph"]["holds"]
            .as_array()
            .unwrap()
            .contains(&json!("ownership_missing_workflow_id:par2.repair")));

        let mut unlinked_action = base;
        unlinked_action["ownership_graph"]["dependencies"] =
            json!([{"from": "sonarr.monitor", "to": "sabnzbd.native", "kind": "workflow"}]);
        let res_unlinked = check_manifest(&unlinked_action, &inventory)?;
        assert_eq!(res_unlinked["safety_hold"], true);
        assert_eq!(
            res_unlinked["ownership_graph"]["holds"],
            json!(["ownership_missing_dependency:par2.repair"])
        );
        Ok(())
    }

    #[test]
    fn ownership_graph_simple_valid_zero_dependencies_with_consumer_passes() -> Result<()> {
        let (inventory, mut manifest) = sample_graph_inventory_and_manifest();
        manifest["required_workflows"] = json!([manifest["required_workflows"][0].clone()]);
        manifest["ownership_graph"]["owners"] =
            json!([manifest["ownership_graph"]["owners"][0].clone()]);
        manifest["ownership_graph"]["dependencies"] = json!([]);

        let ok = check_manifest(&manifest, &inventory)?;
        assert_eq!(ok["safety_hold"], false);
        assert_eq!(ok["ownership_evidence_present"], true);
        assert_eq!(ok["ownership_graph"]["status"], "ready");
        assert_eq!(ok["ownership_graph"]["dependency_count"], 0);
        assert_eq!(ok["workflows"][0]["status"], "ready");
        Ok(())
    }

    #[test]
    fn ownership_graph_holds_absent_fingerprints_missing_consumers_incomplete_edges_unknown_versions_and_stale_linked_claims(
    ) -> Result<()> {
        let (inventory, base) = sample_graph_inventory_and_manifest();

        let mut absent_owner_fp = base.clone();
        absent_owner_fp["ownership_graph"]["owners"][0]
            .as_object_mut()
            .unwrap()
            .remove("fingerprint");
        let res = check_manifest(&absent_owner_fp, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_missing_fingerprint:sonarr.monitor"])
        );

        let mut absent_consumer_fp = base.clone();
        absent_consumer_fp["ownership_graph"]["consumers"][0]
            .as_object_mut()
            .unwrap()
            .remove("fingerprint");
        let res = check_manifest(&absent_consumer_fp, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_missing_consumer_fingerprint:consumer.media.v1"])
        );

        let mut missing_consumers = base.clone();
        missing_consumers["ownership_graph"]["consumers"] = json!([]);
        let res = check_manifest(&missing_consumers, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_missing_consumers"])
        );

        let mut incomplete_edge = base.clone();
        incomplete_edge["ownership_graph"]["dependencies"][1]
            .as_object_mut()
            .unwrap()
            .remove("kind");
        let res = check_manifest(&incomplete_edge, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_incomplete_dependency:sonarr.monitor->sabnzbd.native"])
        );

        let mut unknown_ver = base.clone();
        unknown_ver["ownership_graph"]["consumers"][0]["version"] = json!("unknown");
        let res = check_manifest(&unknown_ver, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_unknown_consumer_version:consumer.media.v1"])
        );

        let mut stale_action_claim = base;
        stale_action_claim["ownership_graph"]["owners"][2]["fingerprint"] = json!("0".repeat(64));
        let res = check_manifest(&stale_action_claim, &inventory)?;
        assert_eq!(res["safety_hold"], true);
        assert_eq!(
            res["ownership_graph"]["holds"],
            json!(["ownership_stale_fingerprint:par2.repair"])
        );
        Ok(())
    }

    #[test]
    fn ownership_graph_isolates_disconnected_components_and_fails_closed_on_ambiguity() -> Result<()>
    {
        let (mut inventory, mut manifest) = sample_graph_inventory_and_manifest();
        let h1 = "a".repeat(64);
        let fp_runtime = "c".repeat(64);

        inventory["capabilities"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "key": "runtime.helpers",
                "owner": "runtime",
                "disposition": "retained",
                "fingerprint": fp_runtime
            }));
        manifest["build"]["features"]
            .as_array_mut()
            .unwrap()
            .push(json!("runtime"));
        manifest["modules"].as_array_mut().unwrap().push(json!({
            "name": "runtime",
            "feature": "runtime",
            "enabled": true,
            "version": "0.1.0",
            "account": "svc_runtime",
            "verified": true
        }));
        manifest["helpers"].as_array_mut().unwrap().push(json!({
            "name": "ffmpeg",
            "enabled": true,
            "version": "6.1.0",
            "sha256": h1,
            "verified": true
        }));
        manifest["required_workflows"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": "runtime.helpers",
                "ownership": "retained",
                "fallback_policy": "retained_dependency",
                "depends_on_modules": ["runtime"],
                "depends_on_helpers": ["ffmpeg"],
                "requires_ui": false,
                "verified": true,
                "fingerprint": fp_runtime
            }));
        manifest["ownership_graph"]["owners"]
            .as_array_mut()
            .unwrap()
            .extend([
                json!({
                    "id": "runtime.helpers",
                    "kind": "workflow",
                    "scope": "runtime",
                    "component_type": "module",
                    "component": "runtime",
                    "return_point": "runtime.helpers.return",
                    "fingerprint": fp_runtime,
                    "verified": true
                }),
                json!({
                    "id": "ffmpeg.probe",
                    "kind": "action",
                    "scope": "runtime",
                    "component_type": "helper",
                    "component": "ffmpeg",
                    "workflow_id": "runtime.helpers",
                    "return_point": "runtime.helpers.return",
                    "verified": true
                }),
            ]);
        manifest["ownership_graph"]["consumers"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": "consumer.runtime.v1",
                "version": "1.0.0",
                "component_type": "module",
                "component": "runtime",
                "consumes": ["runtime.helpers"],
                "fingerprint": fp_runtime,
                "verified": true
            }));
        manifest["ownership_graph"]["dependencies"]
            .as_array_mut()
            .unwrap()
            .push(json!({"from": "runtime.helpers", "to": "ffmpeg.probe", "kind": "action"}));

        let ok = check_manifest(&manifest, &inventory)?;
        assert_eq!(ok["safety_hold"], false);
        assert_eq!(ok["ownership_graph"]["status"], "ready");
        assert_eq!(ok["workflows"][0]["status"], "ready");
        assert_eq!(ok["workflows"][1]["status"], "ready");
        assert_eq!(ok["workflows"][2]["status"], "ready");

        let mut disabled_par2 = manifest.clone();
        disabled_par2["helpers"][0]["enabled"] = json!(false);
        let held = check_manifest(&disabled_par2, &inventory)?;
        assert_eq!(held["evidence_intake_only"], true);
        assert_eq!(held["qualification_claim"], false);
        assert_eq!(held["safety_hold"], true);
        assert_eq!(held["ownership_graph"]["status"], "held");
        assert_eq!(
            held["ownership_graph"]["holds"],
            json!(["ownership_disabled_component:par2.repair"])
        );
        assert_eq!(held["workflows"][0]["id"], "sonarr.monitor");
        assert_eq!(held["workflows"][0]["status"], "held");
        assert_eq!(
            held["workflows"][0]["holds"],
            json!(["ownership_disabled_component:par2.repair"])
        );
        assert_eq!(held["workflows"][1]["id"], "sabnzbd.native");
        assert_eq!(held["workflows"][1]["status"], "held");
        assert_eq!(
            held["workflows"][1]["holds"],
            json!([
                "disabled_helper:par2",
                "ownership_disabled_component:par2.repair"
            ])
        );
        assert_eq!(held["workflows"][2]["id"], "runtime.helpers");
        assert_eq!(held["workflows"][2]["status"], "ready");
        assert_eq!(held["workflows"][2]["holds"], json!([]));

        let mut ambiguous_ref = manifest.clone();
        ambiguous_ref["ownership_graph"]["owners"][2]["workflow_id"] =
            json!("nonexistent.workflow");
        let res_ambig = check_manifest(&ambiguous_ref, &inventory)?;
        assert_eq!(res_ambig["safety_hold"], true);
        assert_eq!(res_ambig["workflows"][0]["status"], "held");
        assert_eq!(res_ambig["workflows"][1]["status"], "held");
        assert_eq!(res_ambig["workflows"][2]["status"], "held");

        let mut dup_owner = manifest;
        let dup = dup_owner["ownership_graph"]["owners"][1].clone();
        dup_owner["ownership_graph"]["owners"]
            .as_array_mut()
            .unwrap()
            .push(dup);
        let res_dup = check_manifest(&dup_owner, &inventory)?;
        assert_eq!(res_dup["safety_hold"], true);
        assert_eq!(res_dup["workflows"][0]["status"], "held");
        assert_eq!(res_dup["workflows"][1]["status"], "held");
        assert_eq!(res_dup["workflows"][2]["status"], "held");
        Ok(())
    }

    #[test]
    fn local_decision_retain_shadow_only_and_sanitized_return_points() -> Result<()> {
        let (inventory, base) = sample_graph_inventory_and_manifest();

        // 1. Ready strict graph -> shadow_only, evidence-only flags, sorted sanitized return_points.
        let ready = check_manifest(&base, &inventory)?;
        assert_eq!(ready["evidence_intake_only"], true);
        assert_eq!(ready["qualification_claim"], false);
        assert_eq!(ready["safety_hold"], false);
        assert_eq!(
            ready["local_decision"],
            json!({
                "action": "shadow_only",
                "live_switch_authorized": false,
                "retirement_authorized": false,
                "references_source": "declared_inputs",
                "boot_proof": false,
                "live_actions_or_proposals": false,
                "blocked_workflows": [],
                "return_points": [
                    {
                        "owner_id": "par2.repair",
                        "workflow_id": "sabnzbd.native",
                        "reference": "sabnzbd.native.return"
                    },
                    {
                        "owner_id": "sabnzbd.native",
                        "workflow_id": "sabnzbd.native",
                        "reference": "sabnzbd.native.return"
                    },
                    {
                        "owner_id": "sonarr.monitor",
                        "workflow_id": "sonarr.monitor",
                        "reference": "sonarr.monitor.return"
                    }
                ]
            })
        );

        // 2. Held graph (disabled helper) -> retain, sorted deduped blocked_workflows, null ref for held owner.
        let mut held = base.clone();
        held["helpers"][0]["enabled"] = json!(false);
        let held_out = check_manifest(&held, &inventory)?;
        assert_eq!(held_out["safety_hold"], true);
        assert_eq!(held_out["local_decision"]["action"], "retain");
        assert_eq!(held_out["local_decision"]["live_switch_authorized"], false);
        assert_eq!(held_out["local_decision"]["retirement_authorized"], false);
        assert_eq!(
            held_out["local_decision"]["blocked_workflows"],
            json!(["sabnzbd.native", "sonarr.monitor"])
        );
        assert_eq!(
            held_out["local_decision"]["return_points"][0],
            json!({
                "owner_id": "par2.repair",
                "workflow_id": "sabnzbd.native",
                "reference": null
            })
        );

        // 3. Unknown workflow_id on owner -> retain, null workflow_id and null reference.
        let mut unknown = base.clone();
        unknown["ownership_graph"]["owners"][2]["workflow_id"] = json!("nonexistent.workflow");
        let unknown_out = check_manifest(&unknown, &inventory)?;
        assert_eq!(unknown_out["safety_hold"], true);
        assert_eq!(unknown_out["local_decision"]["action"], "retain");
        assert_eq!(
            unknown_out["local_decision"]["blocked_workflows"],
            json!(["sabnzbd.native", "sonarr.monitor"])
        );
        assert_eq!(
            unknown_out["local_decision"]["return_points"][0],
            json!({
                "owner_id": "par2.repair",
                "workflow_id": null,
                "reference": null
            })
        );

        // 4. Absent strict graph -> retain even when workflows are ready, empty return_points.
        let no_graph = check_manifest(&sample_manifest(), &sample_inventory())?;
        assert_eq!(no_graph["ownership_evidence_present"], false);
        assert_eq!(no_graph["safety_hold"], false);
        assert_eq!(no_graph["local_decision"]["action"], "retain");
        assert_eq!(no_graph["local_decision"]["live_switch_authorized"], false);
        assert_eq!(no_graph["local_decision"]["retirement_authorized"], false);
        assert_eq!(no_graph["local_decision"]["blocked_workflows"], json!([]));
        assert_eq!(no_graph["local_decision"]["return_points"], json!([]));

        // 5. Invalid/unsafe return_point (URL / non-opaque value) -> held, retain, null reference, no unsafe echo.
        let mut invalid_rp = base;
        invalid_rp["ownership_graph"]["owners"][0]["return_point"] =
            json!("https://example.com/callback");
        let invalid_out = check_manifest(&invalid_rp, &inventory)?;
        assert_eq!(invalid_out["safety_hold"], true);
        assert_eq!(invalid_out["ownership_graph"]["status"], "held");
        assert_eq!(
            invalid_out["ownership_graph"]["holds"],
            json!(["ownership_invalid_return_point:sonarr.monitor"])
        );
        assert_eq!(invalid_out["local_decision"]["action"], "retain");
        assert_eq!(
            invalid_out["local_decision"]["blocked_workflows"],
            json!(["sonarr.monitor"])
        );
        assert_eq!(
            invalid_out["local_decision"]["return_points"][2],
            json!({
                "owner_id": "sonarr.monitor",
                "workflow_id": "sonarr.monitor",
                "reference": null
            })
        );
        let serialized = serde_json::to_string(&invalid_out)?;
        assert!(!serialized.contains("https://example.com/callback"));
        Ok(())
    }
}
