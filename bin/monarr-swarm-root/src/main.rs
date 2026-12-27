#![forbid(unsafe_code)]
//! Airgapped offline governance root CLI for Monarr Mycelium.
//! Never linked into `bin/monarr`, `monarr-web`, or `monarr-ui`.

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Timelike, Utc};
use clap::{Parser, Subcommand};
use monarr_swarm_crypto::certs::{SwarmSupernodeCert, DOMAIN_SUPERNODE_CERT};
use monarr_swarm_crypto::genesis::{GenesisSupernode, SwarmGenesis};
use monarr_swarm_crypto::governance::{
    GovernanceEpochCheckpoint, RootRotationStatement, RootState, DOMAIN_GOV_CHECKPOINT,
};
use monarr_swarm_crypto::{
    canonical_json_bytes, generate_x25519_pubkey_b64, read_secret_file_nofollow,
    write_secret_file_0600_nofollow, AlgId, SigEnvelope, SwarmSigningKey, MAX_ENVELOPE_BYTES,
    MIN_GENESIS_SUPERNODES,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "monarr-swarm-root",
    about = "Airgapped offline root signing CLI for Monarr Mycelium"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Generate offline root & recovery keys (`0600` `O_NOFOLLOW`) and sign `SwarmGenesis`.
    InitGenesis {
        #[arg(long)]
        out_dir: PathBuf,
        /// JSON file containing `Vec<GenesisSupernode>` (`m >= 4`).
        #[arg(long)]
        supernodes_file: Option<PathBuf>,
        /// Optional dev/test helper generating `N >= 4` synthetic supernode entries.
        #[arg(long)]
        generate_dev_supernodes: Option<usize>,
        /// UTC RFC3339 epoch-aligned timestamp (defaults to current UTC hour).
        #[arg(long)]
        not_before_utc: Option<String>,
        #[arg(long)]
        initial_protocol_version: String,
        #[arg(long = "relay-domain")]
        relay_domains: Vec<String>,
    },
    /// Sign a monthly UTC `GovernanceEpochCheckpoint` offline.
    SignCheckpoint {
        #[arg(long)]
        root_key: PathBuf,
        #[arg(long)]
        genesis_file: PathBuf,
        #[arg(long)]
        out_file: PathBuf,
        #[arg(long)]
        generation: u64,
        #[arg(long)]
        epoch_month: String,
        #[arg(long)]
        min_protocol_version: String,
        #[arg(long)]
        previous_min_protocol_version: Option<String>,
        #[arg(long)]
        announced_utc: Option<String>,
        #[arg(long)]
        sunset_utc: Option<String>,
        #[arg(long)]
        urgent_cve: bool,
        #[arg(long = "relay-domain")]
        relay_domains: Vec<String>,
    },
    /// Batch-renew uniform `180d` `SwarmSupernodeCert` envelopes.
    BatchRenewSupernodes {
        #[arg(long)]
        root_key: PathBuf,
        #[arg(long)]
        genesis_file: PathBuf,
        #[arg(long)]
        supernodes_file: PathBuf,
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Produce a triple-signed `RootRotationStatement` using old, new, and cold recovery keys.
    SignRootRotation {
        #[arg(long)]
        old_root_key: PathBuf,
        #[arg(long)]
        new_root_key: PathBuf,
        #[arg(long)]
        recovery_root_key: PathBuf,
        #[arg(long)]
        genesis_file: PathBuf,
        #[arg(long)]
        new_generation: u64,
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Package a signed envelope (`<= 16 KiB`) with a detached BLAKE3/SHA-256 digest for offline drop.
    ExportTorDrop {
        #[arg(long)]
        input_envelope: PathBuf,
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long)]
        label: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TorDropManifest {
    label: String,
    payload_file: String,
    payload_bytes: usize,
    payload_blake3_hex: String,
    exported_at_utc: DateTime<Utc>,
}

fn load_signing_key(path: &Path) -> Result<SwarmSigningKey> {
    let raw = read_secret_file_nofollow(path, 4096)
        .map_err(|e| anyhow!("load signing key '{}': {e}", path.display()))?;
    SwarmSigningKey::from_pkcs8_der(raw)
        .map_err(|e| anyhow!("parse PKCS#8 key '{}': {e}", path.display()))
}

fn load_genesis_envelope(path: &Path) -> Result<(SigEnvelope<SwarmGenesis>, String)> {
    let raw = read_secret_file_nofollow(path, MAX_ENVELOPE_BYTES)
        .map_err(|e| anyhow!("read genesis '{}': {e}", path.display()))?;
    let env: SigEnvelope<SwarmGenesis> =
        SigEnvelope::from_bounded_json(&raw).map_err(|e| anyhow!("parse genesis envelope: {e}"))?;
    let swarm_id = SwarmGenesis::verify_genesis_envelope(&env)
        .map_err(|e| anyhow!("verify genesis envelope: {e}"))?;
    Ok((env, hex::encode(swarm_id)))
}

fn current_utc_hour() -> DateTime<Utc> {
    let now = Utc::now();
    now.with_minute(0)
        .and_then(|t| t.with_second(0))
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(now)
}

fn parse_rfc3339(raw: &str, label: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .with_context(|| format!("invalid RFC3339 timestamp for {label}: '{raw}'"))
}

fn run_init_genesis(
    out_dir: &Path,
    supernodes_file: Option<&Path>,
    generate_dev_supernodes: Option<usize>,
    not_before_utc: Option<&str>,
    initial_protocol_version: &str,
    relay_domains: Vec<String>,
) -> Result<String> {
    let supernodes: Vec<GenesisSupernode> = match (supernodes_file, generate_dev_supernodes) {
        (Some(path), None) => {
            let bytes = read_secret_file_nofollow(path, 256 * 1024)
                .map_err(|e| anyhow!("read supernodes file: {e}"))?;
            serde_json::from_slice(&bytes).context("parse supernodes JSON")?
        }
        (None, Some(count)) => {
            if count < MIN_GENESIS_SUPERNODES {
                return Err(anyhow!(
                    "genesis requires at least {MIN_GENESIS_SUPERNODES} supernodes (got {count})"
                ));
            }
            let mut list = Vec::with_capacity(count);
            for i in 0..count {
                let sk = SwarmSigningKey::generate()?;
                let x_pk = generate_x25519_pubkey_b64()?;
                let commit = blake3::hash(format!("dev-sn-{i}").as_bytes())
                    .to_hex()
                    .to_string();
                let key_path = out_dir.join(format!("dev-supernode-{i}.pkcs8"));
                write_secret_file_0600_nofollow(&key_path, sk.pkcs8_der(), true)?;
                list.push(GenesisSupernode {
                    cert_id: Uuid::new_v4(),
                    ed25519_pubkey_b64: sk.public_key_b64(),
                    x25519_pubkey_b64: x_pk,
                    capmail_commitment: commit,
                    invite_quota: 50,
                });
            }
            list
        }
        _ => {
            return Err(anyhow!(
                "provide exactly one of --supernodes-file or --generate-dev-supernodes"
            ));
        }
    };

    let not_before = match not_before_utc {
        Some(raw) => parse_rfc3339(raw, "not_before_utc")?,
        None => current_utc_hour(),
    };
    let root_key = SwarmSigningKey::generate()?;
    let recovery_key = SwarmSigningKey::generate()?;
    let genesis = SwarmGenesis::new(
        root_key.public_key_b64(),
        SwarmGenesis::recovery_root_pk_hash_of(&recovery_key.public_key_bytes()),
        not_before,
        supernodes,
        relay_domains,
    )
    .map_err(|e| anyhow!("invalid genesis: {e}"))?;
    let swarm_id_hex = genesis.swarm_id_hex()?;
    let env = genesis.sign_genesis(&root_key)?;
    let state = RootState::from_genesis(
        &genesis,
        &swarm_id_hex,
        initial_protocol_version.to_string(),
        not_before,
    )?;

    write_secret_file_0600_nofollow(&out_dir.join("root.pkcs8"), root_key.pkcs8_der(), true)?;
    write_secret_file_0600_nofollow(
        &out_dir.join("recovery-root.pkcs8"),
        recovery_key.pkcs8_der(),
        true,
    )?;
    write_secret_file_0600_nofollow(
        &out_dir.join("genesis.signed.json"),
        &env.to_bounded_json()?,
        false,
    )?;
    write_secret_file_0600_nofollow(
        &out_dir.join("root-state.json"),
        &canonical_json_bytes(&state)?,
        false,
    )?;
    Ok(swarm_id_hex)
}

#[allow(clippy::too_many_arguments)]
fn run_sign_checkpoint(
    root_key_path: &Path,
    genesis_file: &Path,
    out_file: &Path,
    generation: u64,
    epoch_month: String,
    min_protocol_version: String,
    previous_min_protocol_version: Option<String>,
    announced_utc: Option<&str>,
    sunset_utc: Option<&str>,
    urgent_cve: bool,
    relay_domains: Vec<String>,
) -> Result<SigEnvelope<GovernanceEpochCheckpoint>> {
    let root_key = load_signing_key(root_key_path)?;
    let (gen_env, swarm_id_hex) = load_genesis_envelope(genesis_file)?;
    let announced = announced_utc
        .map(|s| parse_rfc3339(s, "announced_utc"))
        .transpose()?;
    let sunset = sunset_utc
        .map(|s| parse_rfc3339(s, "sunset_utc"))
        .transpose()?;

    let cp = GovernanceEpochCheckpoint {
        generation,
        epoch_month,
        issued_at: Utc::now(),
        active_root_pubkey_b64: root_key.public_key_b64(),
        active_supernode_cert_ids: gen_env
            .payload
            .supernodes
            .iter()
            .map(|s| s.cert_id)
            .collect(),
        min_alg: AlgId::Ed25519V1,
        min_protocol_version: min_protocol_version.clone(),
        previous_min_protocol_version: previous_min_protocol_version.clone(),
        announced_utc: announced,
        sunset_utc: sunset,
        urgent_cve,
        urgent_cve_cosigs: Vec::new(),
        trusted_zk_relay_domains: if relay_domains.is_empty() {
            gen_env.payload.trusted_zk_relay_domains
        } else {
            relay_domains
        },
    };
    let prior = previous_min_protocol_version
        .as_deref()
        .unwrap_or(&min_protocol_version);
    if !urgent_cve {
        cp.validate_sunset_and_fields(&swarm_id_hex, prior, &[])
            .map_err(|e| anyhow!("checkpoint sunset validation failed: {e}"))?;
    } else {
        // Offline root pre-signs urgent CVE checkpoint; K-of-M Supernode co-sigs are collected
        // before activation by nodes.
        let (Some(a), Some(s)) = (cp.announced_utc, cp.sunset_utc) else {
            return Err(anyhow!(
                "urgent_cve requires --announced-utc and --sunset-utc"
            ));
        };
        if s - a < Duration::hours(72) {
            return Err(anyhow!("urgent_cve sunset lead must be >= 72h"));
        }
    }
    let env = SigEnvelope::sign(&root_key, DOMAIN_GOV_CHECKPOINT, &swarm_id_hex, cp)?;
    write_secret_file_0600_nofollow(out_file, &env.to_bounded_json()?, false)?;
    Ok(env)
}

fn run_batch_renew_supernodes(
    root_key_path: &Path,
    genesis_file: &Path,
    supernodes_file: &Path,
    out_file: &Path,
) -> Result<Vec<SigEnvelope<SwarmSupernodeCert>>> {
    let root_key = load_signing_key(root_key_path)?;
    let (_gen_env, swarm_id_hex) = load_genesis_envelope(genesis_file)?;
    let bytes = read_secret_file_nofollow(supernodes_file, 256 * 1024)
        .map_err(|e| anyhow!("read supernodes list: {e}"))?;
    let specs: Vec<GenesisSupernode> =
        serde_json::from_slice(&bytes).context("parse supernodes JSON")?;
    if specs.len() < MIN_GENESIS_SUPERNODES {
        return Err(anyhow!(
            "renewal cohort must have at least {MIN_GENESIS_SUPERNODES} supernodes"
        ));
    }
    let issued_at = Utc::now();
    let mut out = Vec::with_capacity(specs.len());
    for sn in specs {
        let cert = SwarmSupernodeCert::new_uniform(
            sn.cert_id,
            sn.ed25519_pubkey_b64,
            sn.x25519_pubkey_b64,
            sn.capmail_commitment,
            sn.invite_quota,
            issued_at,
        );
        cert.validate(issued_at)?;
        out.push(SigEnvelope::sign(
            &root_key,
            DOMAIN_SUPERNODE_CERT,
            &swarm_id_hex,
            cert,
        )?);
    }
    write_secret_file_0600_nofollow(out_file, &canonical_json_bytes(&out)?, false)?;
    Ok(out)
}

fn run_sign_root_rotation(
    old_root_key_path: &Path,
    new_root_key_path: &Path,
    recovery_root_key_path: &Path,
    genesis_file: &Path,
    new_generation: u64,
    out_file: &Path,
) -> Result<RootRotationStatement> {
    let old_key = load_signing_key(old_root_key_path)?;
    let recovery_key = load_signing_key(recovery_root_key_path)?;
    let (gen_env, swarm_id_hex) = load_genesis_envelope(genesis_file)?;
    let new_key = if new_root_key_path.exists() {
        load_signing_key(new_root_key_path)?
    } else {
        let generated = SwarmSigningKey::generate()?;
        write_secret_file_0600_nofollow(new_root_key_path, generated.pkcs8_der(), true)?;
        generated
    };
    let expected_hash = SwarmGenesis::recovery_root_pk_hash_of(&recovery_key.public_key_bytes());
    if expected_hash != gen_env.payload.recovery_root_pk_hash {
        return Err(anyhow!(
            "recovery root key does not match genesis recovery_root_pk_hash commitment"
        ));
    }
    let stmt = RootRotationStatement::sign(
        &swarm_id_hex,
        new_generation,
        &old_key,
        &new_key,
        &recovery_key,
        Utc::now(),
    )?;
    write_secret_file_0600_nofollow(out_file, &canonical_json_bytes(&stmt)?, false)?;
    Ok(stmt)
}

fn run_export_tor_drop(
    input_envelope: &Path,
    out_dir: &Path,
    label: &str,
) -> Result<TorDropManifest> {
    let safe_label = label
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect::<String>();
    if safe_label.is_empty() || safe_label.contains("..") {
        return Err(anyhow!("invalid export label '{label}'"));
    }
    let raw = read_secret_file_nofollow(input_envelope, MAX_ENVELOPE_BYTES)
        .map_err(|e| anyhow!("read envelope for tor drop: {e}"))?;
    let val: serde_json::Value =
        serde_json::from_slice(&raw).context("envelope must be valid JSON")?;
    let canonical = canonical_json_bytes(&val)?;
    if canonical.len() > MAX_ENVELOPE_BYTES {
        return Err(anyhow!(
            "canonical envelope exceeds {MAX_ENVELOPE_BYTES} bytes"
        ));
    }
    let payload_file = format!("{safe_label}.signed.json");
    let manifest_file = format!("{safe_label}.manifest.json");
    let digest = blake3::hash(&canonical).to_hex().to_string();
    let manifest = TorDropManifest {
        label: safe_label,
        payload_file: payload_file.clone(),
        payload_bytes: canonical.len(),
        payload_blake3_hex: digest,
        exported_at_utc: Utc::now(),
    };
    write_secret_file_0600_nofollow(&out_dir.join(&payload_file), &canonical, false)?;
    write_secret_file_0600_nofollow(
        &out_dir.join(&manifest_file),
        &canonical_json_bytes(&manifest)?,
        false,
    )?;
    Ok(manifest)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Command::InitGenesis {
            out_dir,
            supernodes_file,
            generate_dev_supernodes,
            not_before_utc,
            initial_protocol_version,
            relay_domains,
        } => {
            let swarm_id = run_init_genesis(
                &out_dir,
                supernodes_file.as_deref(),
                generate_dev_supernodes,
                not_before_utc.as_deref(),
                &initial_protocol_version,
                relay_domains,
            )?;
            println!("{swarm_id}");
        }
        Command::SignCheckpoint {
            root_key,
            genesis_file,
            out_file,
            generation,
            epoch_month,
            min_protocol_version,
            previous_min_protocol_version,
            announced_utc,
            sunset_utc,
            urgent_cve,
            relay_domains,
        } => {
            let _ = run_sign_checkpoint(
                &root_key,
                &genesis_file,
                &out_file,
                generation,
                epoch_month,
                min_protocol_version,
                previous_min_protocol_version,
                announced_utc.as_deref(),
                sunset_utc.as_deref(),
                urgent_cve,
                relay_domains,
            )?;
            println!("{}", out_file.display());
        }
        Command::BatchRenewSupernodes {
            root_key,
            genesis_file,
            supernodes_file,
            out_file,
        } => {
            let certs =
                run_batch_renew_supernodes(&root_key, &genesis_file, &supernodes_file, &out_file)?;
            println!("renewed {}", certs.len());
        }
        Command::SignRootRotation {
            old_root_key,
            new_root_key,
            recovery_root_key,
            genesis_file,
            new_generation,
            out_file,
        } => {
            let _ = run_sign_root_rotation(
                &old_root_key,
                &new_root_key,
                &recovery_root_key,
                &genesis_file,
                new_generation,
                &out_file,
            )?;
            println!("{}", out_file.display());
        }
        Command::ExportTorDrop {
            input_envelope,
            out_dir,
            label,
        } => {
            let manifest = run_export_tor_drop(&input_envelope, &out_dir, &label)?;
            println!("{}", manifest.payload_blake3_hex);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn offline_root_cli_full_round_trip_and_0600_custody() {
        let dir = tempfile::tempdir().unwrap();
        let gen_dir = dir.path().join("gen");

        // m < 4 must fail closed.
        assert!(run_init_genesis(&gen_dir, None, Some(3), None, "1.0.0", vec![]).is_err());

        let swarm_id = run_init_genesis(
            &gen_dir,
            None,
            Some(5),
            Some("2026-12-01T00:00:00Z"),
            "1.0.0",
            vec!["relay.example.org".into()],
        )
        .unwrap();
        assert_eq!(swarm_id.len(), 64);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["root.pkcs8", "recovery-root.pkcs8", "genesis.signed.json"] {
                let mode = fs::metadata(gen_dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "expected 0600 on {name}");
            }
        }

        // Checkpoint with < 30d sunset lead must fail closed.
        let bad_cp = dir.path().join("bad-cp.json");
        assert!(run_sign_checkpoint(
            &gen_dir.join("root.pkcs8"),
            &gen_dir.join("genesis.signed.json"),
            &bad_cp,
            0,
            "2026-12".into(),
            "1.1.0".into(),
            Some("1.0.0".into()),
            Some("2026-12-01T00:00:00Z"),
            Some("2026-12-10T00:00:00Z"),
            false,
            vec![],
        )
        .is_err());

        // Checkpoint with 30d sunset lead succeeds and exports cleanly via tor drop.
        let cp_path = dir.path().join("cp.signed.json");
        let cp_env = run_sign_checkpoint(
            &gen_dir.join("root.pkcs8"),
            &gen_dir.join("genesis.signed.json"),
            &cp_path,
            0,
            "2026-12".into(),
            "1.1.0".into(),
            Some("1.0.0".into()),
            Some("2026-12-01T00:00:00Z"),
            Some("2026-12-31T00:00:00Z"),
            false,
            vec![],
        )
        .unwrap();
        let (gen_env, verified_swarm_id) =
            load_genesis_envelope(&gen_dir.join("genesis.signed.json")).unwrap();
        assert_eq!(verified_swarm_id, swarm_id);
        let mut state = RootState::from_genesis(
            &gen_env.payload,
            &swarm_id,
            "1.0.0".into(),
            gen_env.payload.not_before_utc,
        )
        .unwrap();
        assert!(state.apply_checkpoint(&cp_env, &[], Utc::now()).is_ok());

        // Batch-renew 5 uniform 180d Supernode certs.
        let sn_json = dir.path().join("sns.json");
        fs::write(
            &sn_json,
            serde_json::to_vec(&gen_env.payload.supernodes).unwrap(),
        )
        .unwrap();
        let renewed = run_batch_renew_supernodes(
            &gen_dir.join("root.pkcs8"),
            &gen_dir.join("genesis.signed.json"),
            &sn_json,
            &dir.path().join("renewed.json"),
        )
        .unwrap();
        assert_eq!(renewed.len(), 5);
        let root_key = load_signing_key(&gen_dir.join("root.pkcs8")).unwrap();
        for env in &renewed {
            assert!(env
                .payload
                .verify(env, &root_key.public_key_bytes(), &swarm_id, Utc::now())
                .is_ok());
        }

        // Triple-signed root rotation verifies against genesis recovery commitment.
        let rot = run_sign_root_rotation(
            &gen_dir.join("root.pkcs8"),
            &gen_dir.join("root-next.pkcs8"),
            &gen_dir.join("recovery-root.pkcs8"),
            &gen_dir.join("genesis.signed.json"),
            1,
            &dir.path().join("rotation.json"),
        )
        .unwrap();
        assert!(state.apply_root_rotation(&rot, Utc::now()).is_ok());
        assert_eq!(state.generation, 1);

        // Tor drop export matches canonical BLAKE3 digest.
        let drop_dir = dir.path().join("drop");
        let manifest = run_export_tor_drop(&cp_path, &drop_dir, "2026-12-cp").unwrap();
        let drop_bytes = fs::read(drop_dir.join(&manifest.payload_file)).unwrap();
        assert_eq!(
            blake3::hash(&drop_bytes).to_hex().to_string(),
            manifest.payload_blake3_hex
        );
    }
}
