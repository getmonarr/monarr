//! Local-only compatibility checks. References are operator-supplied binaries.
//! Reports identify fixture and reference by hash and omit paths and tags.
use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use monarr_probe::{probe, probe_header, reference_probe, Profile};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

mod bundle;
mod coverage;
mod docs_parity;
mod installation_profile;
mod verify;
mod website;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Check documentation and packaging invariants.
    DocsParity {
        #[arg(long)]
        repo_root: Option<PathBuf>,
    },
    /// Stage and validate the public static website.
    Website,
    /// Enforce gzip budgets of 2 MiB at startup and 64 KiB for the on-demand globe module.
    Bundle {
        /// Validate a staged dist before replacing the served assets.
        #[arg(long)]
        staged_dist: Option<PathBuf>,
    },
    /// Plan isolated failure and recovery scenarios in this checkout.
    Chaos {
        /// Run the local fixtures and require one passing result per scenario.
        #[arg(long)]
        run: bool,
    },
    /// Print the local checks selected by the given repository-relative paths.
    Verify {
        /// Execute selected checks locally.
        #[arg(long)]
        run: bool,
        files: Vec<String>,
    },
    /// Validate the API and workflow inventory, optionally with local observations.
    Coverage {
        /// Include every capability and its stable fingerprint.
        #[arg(long)]
        json: bool,
        /// Include the compiler, source hashes and feature closures.
        #[arg(long)]
        candidate: bool,
        /// Read scoped observations from a JSON file outside the checkout.
        #[arg(long)]
        overlay: Option<PathBuf>,
    },
    /// Validate one redacted installation manifest against canonical workflows and safety holds.
    CheckInstallation {
        /// Path to one redacted installation manifest JSON file outside the checkout.
        manifest: PathBuf,
    },
    /// Compare projected metadata against a specific, local FFprobe executable.
    Probe {
        #[arg(long)]
        reference: PathBuf,
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=30))]
        runs: u8,
        #[arg(required = true)]
        fixtures: Vec<PathBuf>,
    },
    /// Reject drift between two machine-readable xtask probe reports.
    Compare {
        baseline: PathBuf,
        candidate: PathBuf,
    },
}

fn digest(path: &Path) -> Result<String> {
    ensure!(path.metadata()?.is_file(), "expected a regular file");
    let mut hash = Sha256::new();
    let mut reader = File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = io::Read::read(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

// Compare every produced field, requiring the same number and order of streams.
// ffprobe has many additional fields outside this projection. A narrower native
// projection must change the stored schema and trigger review.
fn compare(
    native: &Value,
    reference: &Value,
    key: String,
    fields: &mut Vec<String>,
    mismatches: &mut Vec<String>,
) {
    match (native, reference) {
        (Value::Object(a), Value::Object(b)) if !a.is_empty() => {
            for (k, v) in a {
                let name = format!("{key}/{k}");
                if let Some(other) = b.get(k) {
                    compare(v, other, name, fields, mismatches);
                } else {
                    mismatches.push(name);
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() && !a.is_empty() => {
            for (i, (v, other)) in a.iter().zip(b).enumerate() {
                compare(v, other, format!("{key}/{i}"), fields, mismatches);
            }
        }
        _ if native == reference
            && !native.is_null()
            && !native.is_array()
            && !native.is_object() =>
        {
            fields.push(key)
        }
        _ => mismatches.push(key),
    }
}

async fn measure(path: &Path, reference: &Path, runs: u8) -> Result<Value> {
    let hash = digest(path)?;
    let mut native_us = Vec::new();
    let mut reference_us = Vec::new();
    let mut previous = None;
    let mut result = Value::Null;
    for _ in 0..runs {
        let start = Instant::now();
        let (native, coverage) = match probe(path)? {
            Some(v) => (v, "metadata"),
            None => (
                probe_header(path)?.partial.context("unsupported fixture")?,
                "partial_header",
            ),
        };
        native_us.push(start.elapsed().as_micros() as u64);
        let start = Instant::now();
        let output = reference_probe(reference, path, Profile::Metadata).await?;
        reference_us.push(start.elapsed().as_micros() as u64);
        ensure!(
            output.status.success() && output.stderr.is_empty(),
            "FFprobe rejected fixture"
        );
        let expected: Value = serde_json::from_slice(&output.stdout)?;
        let (mut fields, mut mismatches) = (vec![], vec![]);
        compare(
            &native,
            &expected,
            String::new(),
            &mut fields,
            &mut mismatches,
        );
        let projection = hex::encode(Sha256::digest(serde_json::to_vec(&native)?));
        result = json!({"fixture_sha256":hash,"projection_sha256":projection,"coverage":coverage,
            "fields":fields,"mismatches":mismatches});
        if let Some(last) = previous.replace(result.clone()) {
            ensure!(last == result, "nondeterministic result");
        }
    }
    ensure!(hash == digest(path)?, "fixture changed during measurement");
    Ok(json!({"result":result, "timings_us":{"native":native_us,"reference_process":reference_us}}))
}

fn contract(report: &Value) -> Result<Vec<Value>> {
    ensure!(report["schema"] == "monarr.probe.v1", "bad report schema");
    let mut results = vec![];
    for item in report["cases"].as_array().context("missing results")? {
        let r = &item["result"];
        ensure!(
            r["mismatches"] == json!([])
                && r["fields"].as_array().is_some_and(|a| !a.is_empty())
                && r["fixture_sha256"].is_string()
                && r["projection_sha256"].is_string(),
            "projection comparison failed"
        );
        results.push(r.clone());
    }
    ensure!(!results.is_empty(), "empty fixture suite");
    results.sort_by(|a, b| {
        a["fixture_sha256"]
            .as_str()
            .cmp(&b["fixture_sha256"].as_str())
    });
    Ok(results)
}

fn report(path: &Path) -> Result<Value> {
    let file = File::open(path)?;
    ensure!(file.metadata()?.len() <= 16 << 20, "report too large");
    Ok(serde_json::from_reader(file.take(16 << 20))?)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    match Cli::parse().task {
        Task::Verify { files, run } => verify::run(&files, run)?,
        Task::DocsParity { repo_root } => docs_parity::run(
            &repo_root.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")),
        )?,
        Task::Website => website::run()?,
        Task::Bundle { staged_dist } => bundle::run(staged_dist.as_deref())?,
        Task::Chaos { run } => verify::chaos(run)?,
        Task::Coverage {
            json,
            candidate,
            overlay,
        } => {
            let result = coverage::evaluate(json, candidate, overlay.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Task::CheckInstallation { manifest } => {
            let result = installation_profile::evaluate(&manifest)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Task::Probe {
            reference,
            fixtures,
            runs,
        } => {
            let reference = reference.canonicalize()?;
            let identity = digest(&reference)?;
            let mut cases = Vec::new();
            for path in fixtures {
                cases.push(measure(&path, &reference, runs).await?);
            }
            ensure!(
                identity == digest(&reference)?,
                "reference changed during measurement"
            );
            let out = json!({"schema":"monarr.probe.v1","reference_sha256":identity,"cases":cases});
            println!("{}", serde_json::to_string_pretty(&out)?);
            contract(&out)?;
        }
        Task::Compare {
            baseline,
            candidate,
        } => {
            let (before, after) = (report(&baseline)?, report(&candidate)?);
            if contract(&before)? != contract(&after)? {
                bail!("fixture, metadata or field coverage drifted");
            }
            println!(
                "Projections match. Reference changed = {}",
                before["reference_sha256"] != after["reference_sha256"]
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn added_reference_tags_are_ignored_but_missing_fields_and_extra_tracks_fail() {
        let a = json!({"streams":[{"width":720}]});
        for (b, ok) in [
            (json!({"streams":[{"width":720,"tags":{}}]}), true),
            (json!({"streams":[{}]}), false),
            (json!({"streams":[{"width":720},{}]}), false),
            (json!({"streams":[{"width":"720"}]}), false),
        ] {
            let (mut fields, mut mismatches) = (vec![], vec![]);
            compare(&a, &b, String::new(), &mut fields, &mut mismatches);
            assert_eq!(mismatches.is_empty(), ok);
        }
    }
}
