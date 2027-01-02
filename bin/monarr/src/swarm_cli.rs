//! CLI surface for Monarr Mycelium (`monarr mycelium`, aliases `myc` / `swarm`).
//!
//! Security invariants:
//! - All mutating subcommands default to `--dry-run` (pass `--execute` to apply).
//! - Secret/token intake is strictly **stdin-only** (`--token-stdin`, `--voucher-stdin`);
//!   any positional/flag argument containing a raw `scap1.`/`svch1.`/`cap1.` token is rejected
//!   to prevent process-table (`ps`) leaks.

use anyhow::{bail, Result};
use clap::{Args, Subcommand};
use monarr_core::{ModuleId, MonarrConfig, SecretString};
use monarr_kernel::ControlPlane;
use monarr_swarm::EmbeddedRead;
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

#[derive(Args, Debug, Clone)]
pub struct MyceliumArgs {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub action: MyceliumCommands,
}

#[derive(Subcommand, Debug, Clone)]
pub enum MyceliumCommands {
    /// Show local standing, lease and epoch expiry, catalog age, and transport availability
    Status,
    /// Show standing state, balance, clawback debt, and obligations
    Standing,
    /// Show known membership tree edges and counts
    Tree,
    /// Search the local Mycelium catalog FTS5 index
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Preview or issue an invite (dry-run by default)
    Invite {
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value_t = 1)]
        max_uses: u32,
        /// Install a signed standing lease from stdin with --membership and --swarm-id.
        #[arg(long)]
        token_stdin: bool,
        /// Local JSON with genesis, certificate and witness-signed subnet_attestations. Only needed for enrollment.
        #[arg(long, requires = "token_stdin")]
        membership: Option<std::path::PathBuf>,
        /// Independently pinned genesis identifier for the standing lease.
        #[arg(long, requires = "token_stdin")]
        swarm_id: Option<String>,
        /// Execute mutation (defaults to safe dry-run)
        #[arg(long)]
        execute: bool,
    },
    /// Preview or execute an adoption certificate (dry-run by default)
    Adopt {
        #[arg(long)]
        member_id: String,
        #[arg(long)]
        new_parent_id: String,
        #[arg(long)]
        certificate: std::path::PathBuf,
        #[arg(long)]
        execute: bool,
    },
    /// Preview or apply a subtree freeze order (dry-run by default)
    Freeze {
        #[arg(long)]
        member_id: String,
        #[arg(long)]
        order: std::path::PathBuf,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        execute: bool,
    },
    /// Preview or toggle Cryo-Freeze preservation mode (dry-run by default)
    Cryo {
        #[arg(long, required_unless_present = "disable", conflicts_with = "disable")]
        enable: bool,
        #[arg(long)]
        disable: bool,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        execute: bool,
    },
    /// List or create Mycelium requests (create defaults to dry-run)
    Request {
        #[command(subcommand)]
        sub: RequestCommands,
    },
    /// List or submit Mycelium bad-upload flags (submit defaults to dry-run)
    Flag {
        #[command(subcommand)]
        sub: FlagCommands,
    },
    /// Inspect/preview or update Ingest-to-Swarm policy (set defaults to dry-run)
    Ingest {
        #[command(subcommand)]
        sub: IngestCommands,
    },
    /// Preview or redeem/reconcile a voucher via stdin only (`--voucher-stdin`)
    Voucher {
        #[command(subcommand)]
        sub: VoucherCommands,
    },
    /// Activate or confirm a hosted billing seat via stdin only (`--ticket-stdin` / `--proof-stdin`)
    Billing {
        #[command(subcommand)]
        sub: BillingCommands,
    },
    /// Check Mycelium database integrity, journal modes, and catalog cache use
    Doctor,
}

#[derive(Subcommand, Debug, Clone)]
pub enum RequestCommands {
    List,
    Create {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "movie")]
        media_kind: String,
        #[arg(long)]
        escrow_mbp: i64,
        #[arg(long)]
        execute: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum FlagCommands {
    List,
    Submit {
        #[arg(long)]
        info_hash: String,
        #[arg(long)]
        reason_code: String,
        #[arg(long, default_value = "quality")]
        severity_class: String,
        #[arg(long)]
        execute: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum IngestCommands {
    Policy,
    Preview {
        #[arg(long)]
        media_file_id: Option<String>,
        #[arg(long)]
        source_backend: Option<String>,
        #[arg(long)]
        source_tracker_domain: Option<String>,
    },
    Set {
        #[arg(long)]
        auto_publish: Option<bool>,
        #[arg(long)]
        auto_cross_seed: Option<bool>,
        #[arg(long)]
        allow_qbittorrent: Option<bool>,
        /// Recheck existing imports at startup and periodically.
        #[arg(long)]
        auto_backfill: Option<bool>,
        #[arg(long)]
        max_per_hour: Option<u32>,
        #[arg(long)]
        require_probe_ok: Option<bool>,
        #[arg(long)]
        execute: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum VoucherCommands {
    Redeem {
        /// Read voucher bearer token strictly from stdin (never CLI args)
        #[arg(long, required = true)]
        voucher_stdin: bool,
        #[arg(long)]
        execute: bool,
    },
    /// Reconcile an uncertain prior voucher redemption outcome
    Reconcile {
        #[arg(long)]
        execute: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum BillingCommands {
    /// Activate a hosted billing seat using a signed CohortLaunchTicket via stdin
    ActivateSeat {
        /// Read CohortLaunchTicket (`svch1.*`) strictly from stdin (never CLI args)
        #[arg(long, required = true)]
        ticket_stdin: bool,
        #[arg(long)]
        execute: bool,
    },
    /// Confirm activation of a hosted billing seat using an ActivationProofToken via stdin
    ConfirmActivation {
        /// Read ActivationProofToken (`svch1.*`) strictly from stdin (never CLI args)
        #[arg(long, required = true)]
        proof_stdin: bool,
        #[arg(long)]
        execute: bool,
    },
}

/// Reject any CLI argument containing a raw `scap1.`, `svch1.`, or `cap1.` bearer token
/// to prevent process-table (`ps`) exposure.
pub fn reject_cli_arg_tokens(
    raw_args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
) -> Result<()> {
    for arg in raw_args {
        let low = arg.as_ref().to_string_lossy().to_ascii_lowercase();
        if low.contains("scap1.") || low.contains("svch1.") || low.contains("cap1.") {
            bail!(
                "refusing raw bearer token in CLI arguments (ps leak prevention); pass --token-stdin, --voucher-stdin, --ticket-stdin, or --proof-stdin"
            );
        }
    }
    Ok(())
}

/// Read a single bounded bearer token from a reader (stdin) and trim whitespace.
pub fn read_secret_from_reader<R: Read>(mut reader: R) -> Result<String> {
    let mut buf = Vec::new();
    reader.by_ref().take(16387).read_to_end(&mut buf)?;
    if buf.len() > 16386 {
        bail!("stdin secret exceeds maximum 16 KiB");
    }
    let text = String::from_utf8(buf)?;
    let trimmed = text.trim().to_string();
    if trimmed.len() > 16384 {
        bail!("stdin secret exceeds maximum 16 KiB");
    }
    if trimmed.is_empty() {
        bail!("stdin secret was empty");
    }
    Ok(trimmed)
}

enum Dispatch {
    Read(EmbeddedRead),
    Exclusive(&'static str, Value),
}

fn build_dispatch_request(action: &MyceliumCommands) -> Dispatch {
    let (name, payload) = match action {
        MyceliumCommands::Status => return Dispatch::Read(EmbeddedRead::Status),
        MyceliumCommands::Standing => return Dispatch::Read(EmbeddedRead::Standing),
        MyceliumCommands::Tree => return Dispatch::Read(EmbeddedRead::Tree),
        MyceliumCommands::Search { query, limit } => {
            return Dispatch::Read(EmbeddedRead::Search {
                query: query.clone(),
                limit: *limit,
            });
        }
        MyceliumCommands::Invite {
            note,
            max_uses,
            execute,
            ..
        } => {
            let body = json!({
                "note": note,
                "max_uses": max_uses,
                "dry_run": !*execute,
            });
            ("invites", body)
        }
        MyceliumCommands::Adopt {
            member_id,
            new_parent_id,
            execute,
            ..
        } => (
            "adopt",
            json!({
                "member_id": member_id,
                "new_parent_id": new_parent_id,
                "dry_run": !*execute,
            }),
        ),
        MyceliumCommands::Freeze {
            member_id,
            reason,
            execute,
            ..
        } => (
            "subtree_freeze",
            json!({
                "member_id": member_id,
                "reason": reason,
                "dry_run": !*execute,
            }),
        ),
        MyceliumCommands::Cryo {
            enable,
            reason,
            execute,
            ..
        } => (
            "cryo_freeze",
            json!({
                "enabled": enable,
                "reason": reason,
                "dry_run": !*execute,
            }),
        ),
        MyceliumCommands::Request { sub } => match sub {
            RequestCommands::List => return Dispatch::Read(EmbeddedRead::Requests),
            RequestCommands::Create {
                title,
                media_kind,
                escrow_mbp,
                execute,
            } => (
                "request_create",
                json!({
                    "title": title,
                    "media_kind": media_kind,
                    "escrow_mbp": escrow_mbp,
                    "dry_run": !*execute,
                }),
            ),
        },
        MyceliumCommands::Flag { sub } => match sub {
            FlagCommands::List => return Dispatch::Read(EmbeddedRead::Flags),
            FlagCommands::Submit {
                info_hash,
                reason_code,
                severity_class,
                execute,
            } => (
                "flag_submit",
                json!({
                    "info_hash_v1": info_hash,
                    "reason_code": reason_code,
                    "severity_class": severity_class,
                    "dry_run": !*execute,
                }),
            ),
        },
        MyceliumCommands::Ingest { sub } => match sub {
            IngestCommands::Policy => return Dispatch::Read(EmbeddedRead::IngestPolicy),
            IngestCommands::Preview {
                media_file_id,
                source_backend,
                source_tracker_domain,
            } => (
                "ingest_preview",
                json!({
                    "media_file_id": media_file_id,
                    "source_backend": source_backend,
                    "source_tracker_domain": source_tracker_domain,
                    "dry_run": true,
                }),
            ),
            IngestCommands::Set {
                auto_publish,
                auto_cross_seed,
                allow_qbittorrent,
                auto_backfill,
                max_per_hour,
                require_probe_ok,
                execute,
            } => (
                "ingest_policy_set",
                json!({
                    "auto_publish_enabled": auto_publish,
                    "auto_cross_seed_enabled": auto_cross_seed,
                    "allow_qbittorrent": allow_qbittorrent,
                    "auto_backfill_enabled": auto_backfill,
                    "max_auto_publishes_per_hour": max_per_hour,
                    "require_probe_ok": require_probe_ok,
                    "dry_run": !*execute,
                }),
            ),
        },
        MyceliumCommands::Voucher { sub } => match sub {
            VoucherCommands::Redeem { execute, .. } => {
                let body = json!({ "dry_run": !*execute });
                ("voucher_redeem", body)
            }
            VoucherCommands::Reconcile { execute } => {
                ("voucher_reconcile", json!({ "dry_run": !*execute }))
            }
        },
        MyceliumCommands::Billing { sub } => match sub {
            BillingCommands::ActivateSeat { execute, .. } => {
                ("billing_activate_seat", json!({ "dry_run": !*execute }))
            }
            BillingCommands::ConfirmActivation { execute, .. } => (
                "billing_confirm_activation",
                json!({ "dry_run": !*execute }),
            ),
        },
        MyceliumCommands::Doctor => return Dispatch::Read(EmbeddedRead::Diagnostics),
    };
    Dispatch::Exclusive(name, payload)
}

// Two configurations can share a Monarr database yet select different
// swarm-data directories. Never ask the daemon to open a supplied path.
#[cfg(unix)]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmbeddedRequest {
    profile: Option<[u64; 2]>,
    read: EmbeddedRead,
}

#[cfg(unix)]
impl EmbeddedRequest {
    fn new(cfg: &MonarrConfig, read: EmbeddedRead) -> Self {
        Self {
            profile: monarr_swarm::SwarmPaths::new(cfg.general.data_dir.join("swarm-data"))
                .root_identity()
                .ok(),
            read,
        }
    }

    pub(crate) async fn serve(self, rt: &crate::MonarrRuntime) -> monarr_core::Result<Value> {
        if self.profile.is_none() || self.profile != rt.swarm.paths().root_identity().ok() {
            return Err(monarr_core::MonarrError::Policy(
                "embedded Mycelium profile mismatch".into(),
            ));
        }
        rt.read_embedded_mycelium(self.read).await
    }
}

async fn execute(cfg: MonarrConfig, action: &MyceliumCommands) -> Result<Value> {
    let (dispatch_action, mut payload) = match build_dispatch_request(action) {
        Dispatch::Read(read) => {
            if !cfg.modules.swarm {
                bail!("Mycelium disabled");
            }
            #[cfg(unix)]
            {
                let request = crate::local_status::LocalRequest::EmbeddedMycelium(
                    EmbeddedRequest::new(&cfg, read.clone()),
                );
                // Only absence of the daemon permits the existing offline path.
                // A connected owner's refusal, timeout or bad reply is final.
                if let Some(reply) = crate::local_status::request(&cfg, request).await? {
                    return Ok(reply);
                }
            }
            let rt = crate::MonarrRuntime::build(cfg).await?;
            let result = rt.read_embedded_mycelium(read).await;
            rt.shutdown(Duration::from_secs(2)).await;
            return Ok(result?);
        }
        Dispatch::Exclusive(name, payload) => (name, payload),
    };
    #[cfg(unix)]
    if crate::local_status::is_running(&cfg).await? {
        bail!("this Mycelium command requires exclusive access, stop the embedded daemon first");
    }
    let stdin_secret = match action {
        MyceliumCommands::Invite {
            token_stdin: true, ..
        } => Some(read_secret_from_reader(std::io::stdin())?),
        MyceliumCommands::Voucher {
            sub:
                VoucherCommands::Redeem {
                    voucher_stdin: true,
                    ..
                },
        } => Some(read_secret_from_reader(std::io::stdin())?),
        MyceliumCommands::Billing {
            sub:
                BillingCommands::ActivateSeat {
                    ticket_stdin: true, ..
                },
        } => Some(read_secret_from_reader(std::io::stdin())?),
        MyceliumCommands::Billing {
            sub:
                BillingCommands::ConfirmActivation {
                    proof_stdin: true, ..
                },
        } => Some(read_secret_from_reader(std::io::stdin())?),
        _ => None,
    };

    let stdin_secret = stdin_secret.map(SecretString::new);
    let document = |path: &std::path::Path| -> Result<Value> {
        let file = std::fs::File::open(path)?;
        if !file.metadata()?.is_file() || file.metadata()?.len() > 65536 {
            bail!("expected a regular JSON file up to 64 KiB");
        }
        Ok(serde_json::from_reader(file.take(65537))?)
    };
    match action {
        MyceliumCommands::Invite {
            token_stdin: true,
            membership,
            swarm_id,
            ..
        } => {
            let (Some(path), Some(pin)) = (membership, swarm_id) else {
                bail!("--token-stdin requires --membership and --swarm-id");
            };
            payload["membership"] = document(path)?;
            payload["swarm_id"] = json!(pin);
        }
        MyceliumCommands::Freeze { order, .. } => payload["order"] = document(order)?,
        MyceliumCommands::Adopt { certificate, .. } => {
            payload["certificate"] = document(certificate)?
        }
        _ => {}
    }
    let rt = crate::MonarrRuntime::build(cfg).await?;
    let result = match rt.require_module_enabled(ModuleId::Swarm).await {
        Ok(()) => {
            rt.dispatch_mycelium(dispatch_action, payload, stdin_secret.as_ref(), None)
                .await
        }
        Err(e) => Err(e),
    };
    rt.shutdown(Duration::from_secs(2)).await;

    Ok(result?)
}

pub async fn run_mycelium_cli(cfg: MonarrConfig, args: MyceliumArgs) -> Result<()> {
    let mut value = execute(cfg, &args.action).await?;
    monarr_core::redact_json_secrets(&mut value);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else if let Some(obj) = value.as_object() {
        for (k, v) in obj {
            println!("{k}: {v}");
        }
    } else {
        println!("{value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn exclusive(action: &MyceliumCommands) -> (&'static str, Value) {
        match build_dispatch_request(action) {
            Dispatch::Exclusive(name, body) => (name, body),
            Dispatch::Read(_) => panic!("unexpected relay of an exclusive command"),
        }
    }

    #[derive(Parser)]
    struct Wrapper {
        #[command(subcommand)]
        cmd: TestCmd,
    }

    #[derive(Subcommand)]
    enum TestCmd {
        #[command(visible_aliases = ["myc", "swarm"])]
        Mycelium(MyceliumArgs),
    }

    #[cfg(unix)]
    #[test]
    fn embedded_relay_rejects_credentials_mutations_and_extra_fields() {
        use crate::local_status::LocalRequest;
        let valid = json!({"EmbeddedMycelium":{"profile":[2,1],"read":"Status"}});
        assert!(serde_json::from_value::<LocalRequest>(valid.clone()).is_ok());
        for field in ["actor", "profile_path", "secret", "execute", "dry_run"] {
            let mut injected = valid.clone();
            injected["EmbeddedMycelium"][field] = json!("untrusted");
            assert!(serde_json::from_value::<LocalRequest>(injected).is_err());
        }
        for read in [
            json!("Cryo"),
            json!({"Invite":{"token_stdin":true}}),
            json!({"Search":{"query":"Orbit","limit":1,"execute":true}}),
            json!({"action":"status","payload":{"dry_run":false}}),
        ] {
            let mut injected = valid.clone();
            injected["EmbeddedMycelium"]["read"] = read;
            assert!(serde_json::from_value::<LocalRequest>(injected).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn embedded_relay_matches_in_process_reads_and_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.path().to_owned();
        cfg.general.db_path = Some(tmp.path().join("monarr.db"));
        cfg.modules.swarm = true;
        cfg.modules.bt_external = false;
        let rt = crate::MonarrRuntime::build(cfg.clone()).await.unwrap();
        crate::local_status::start(&rt).await.unwrap();
        let backend = rt.swarm.backend_if_open().await.unwrap();
        for (args, name, input) in [
            ("status", "status", json!({})),
            ("standing", "standing", json!({})),
            ("tree", "tree", json!({})),
            (
                "search Orbit --limit 7",
                "search",
                json!({"query":"Orbit","limit":7}),
            ),
            ("request list", "requests", json!({})),
            ("flag list", "flags", json!({})),
            ("ingest policy", "ingest_policy", json!({})),
            ("doctor", "diagnostics", json!({})),
        ] {
            let parsed = Wrapper::try_parse_from(
                ["monarr", "myc"].into_iter().chain(args.split_whitespace()),
            )
            .unwrap();
            let TestCmd::Mycelium(command) = parsed.cmd;
            let mut direct = rt.dispatch_mycelium(name, input, None, None).await.unwrap();
            monarr_core::redact_json_secrets(&mut direct);
            let mut relayed = execute(cfg.clone(), &command.action).await.unwrap();
            for value in [&mut direct, &mut relayed] {
                value.as_object_mut().unwrap().remove("observed_at");
            }
            assert_eq!(direct, relayed, "{args}");
            if name != "search" {
                let mut observer = rt
                    .swarm_dispatch(name, json!({}), "web:swarm:session:one")
                    .await
                    .unwrap();
                observer.as_object_mut().unwrap().remove("observed_at");
                assert_eq!(direct, observer, "{args}");
            }
            assert!(std::sync::Arc::ptr_eq(
                &backend,
                &rt.swarm.backend_if_open().await.unwrap()
            ));
        }
        drop(backend);
        for actor in ["", "   ", "invalid\nsubject"] {
            let err = rt
                .swarm_dispatch("ingest_backfill", json!({"actor":"not-trusted"}), actor)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("operator required"));
        }
        assert!(rt
            .swarm_dispatch("status", json!({"actor":"spoofed"}), "mcp:one")
            .await
            .is_err());
        // The generic dispatcher must not be an unreviewed policy writer.
        let revision = rt.swarm_policy_revision().await.unwrap();
        let edit = json!({"max_auto_publishes_per_hour":1,"dry_run":false});
        assert!(rt
            .swarm_dispatch("ingest_policy_set", edit.clone(), "mcp:one")
            .await
            .is_err());
        assert!(rt
            .swarm_set_policy(edit.clone(), "", &revision)
            .await
            .is_err());
        assert_eq!(revision, rt.swarm_policy_revision().await.unwrap());
        let err = rt
            .dispatch_mycelium("ingest_backfill", json!({"actor":"spoofed"}), None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("operator required"));
        for args in [
            "cryo --enable --execute",
            "request create --title Orbit --escrow-mbp 1",
            "voucher redeem --voucher-stdin",
        ] {
            let parsed = Wrapper::try_parse_from(
                ["monarr", "swarm"]
                    .into_iter()
                    .chain(args.split_whitespace()),
            )
            .unwrap();
            let TestCmd::Mycelium(command) = parsed.cmd;
            let err = execute(cfg.clone(), &command.action).await.unwrap_err();
            assert!(err.to_string().contains("requires exclusive access"));
        }
        let status = MyceliumCommands::Status;
        assert_eq!(
            execute(cfg.clone(), &status).await.unwrap()["cryo_active"],
            false
        );
        let mut wrong = cfg.clone();
        wrong.general.data_dir = tmp.path().join("different");
        std::fs::create_dir_all(wrong.general.data_dir.join("swarm-data")).unwrap();
        let err = execute(wrong.clone(), &status).await.unwrap_err();
        assert!(err.to_string().contains("profile mismatch"));
        assert!(!wrong.general.data_dir.join("swarm-data/swarm.db").exists());
        {
            let _cutover = rt.try_acquire_transition_write_gate("test").unwrap();
            let err = execute(cfg.clone(), &status).await.unwrap_err();
            assert!(err.to_string().contains("transition cutover"));
            assert!(rt.swarm_policy_revision().await.is_err());
            assert!(rt
                .swarm_set_policy(edit.clone(), "mcp:one", &revision)
                .await
                .is_err());
        }
        rt.apply_module_toggle(ModuleId::Swarm, false)
            .await
            .unwrap();
        assert!(execute(cfg.clone(), &status).await.is_err());
        assert!(rt.swarm_policy_revision().await.is_err());
        assert!(rt.swarm.backend_if_open().await.is_none());
        rt.apply_module_toggle(ModuleId::Swarm, true).await.unwrap();
        assert!(rt
            .swarm_set_policy(edit.clone(), "mcp:one", &revision)
            .await
            .is_err());
        let current = rt.swarm_policy_revision().await.unwrap();
        let applied = rt
            .swarm_set_policy(edit, "mcp:one", &current)
            .await
            .unwrap();
        assert_eq!(applied["policy"]["max_auto_publishes_per_hour"], 1);
        assert_eq!(execute(cfg, &status).await.unwrap()["opened"], true);
        rt.swarm.shutdown_graceful(Duration::from_secs(2)).await;
        assert!(rt
            .swarm_dispatch("status", json!({}), "mcp:one")
            .await
            .is_err());
        assert!(rt.swarm.backend_if_open().await.is_none());
        rt.shutdown_for_exit(Duration::from_secs(5)).await;
    }

    #[test]
    fn cli_aliases_dry_run_defaults_and_stdin_token_rejection() {
        for alias in ["mycelium", "myc", "swarm"] {
            let parsed = Wrapper::try_parse_from(["monarr", alias, "status", "--json"]).unwrap();
            let TestCmd::Mycelium(args) = parsed.cmd;
            assert!(args.json);
            assert!(matches!(args.action, MyceliumCommands::Status));
        }

        // Default is dry_run=true on mutations.
        let inv = Wrapper::try_parse_from(["monarr", "myc", "invite", "--note", "peer"]).unwrap();
        let TestCmd::Mycelium(args) = inv.cmd;
        let (act, body) = exclusive(&args.action);
        assert_eq!(act, "invites");
        assert_eq!(body["dry_run"], true);

        let inv_exec =
            Wrapper::try_parse_from(["monarr", "swarm", "invite", "--token-stdin", "--execute"])
                .unwrap();
        let TestCmd::Mycelium(args) = inv_exec.cmd;
        let (act, body) = exclusive(&args.action);
        assert_eq!(act, "invites");
        assert_eq!(body["dry_run"], false);
        assert!(body.get("token_present").is_none());
        assert!(!body.to_string().contains("scap1."));

        // Raw tokens passed in CLI args are unconditionally rejected.
        for bad in [
            "scap1.secret",
            "svch1.voucher",
            "cap1.capability",
            "--note=scap1.inline",
        ] {
            assert!(reject_cli_arg_tokens(["monarr", bad]).is_err());
        }
        assert!(reject_cli_arg_tokens(["monarr", "myc", "status"]).is_ok());

        for args in [vec!["--execute"], vec!["--enable", "--disable"]] {
            assert!(
                Wrapper::try_parse_from(["monarr", "myc", "cryo"].into_iter().chain(args)).is_err()
            );
        }
        for (switch, enabled) in [("--enable", true), ("--disable", false)] {
            let cmd = Wrapper::try_parse_from(["monarr", "myc", "cryo", switch]).unwrap();
            let TestCmd::Mycelium(args) = cmd.cmd;
            let (_, body) = exclusive(&args.action);
            assert_eq!(body["enabled"], enabled);
            assert_eq!(body["dry_run"], true);
        }

        // Stdin reader trims valid input and rejects oversized payloads.
        let tok = read_secret_from_reader("  svch1.abc  \n".as_bytes()).unwrap();
        assert_eq!(tok, "svch1.abc");
        let huge = vec![b'a'; 17000];
        assert!(read_secret_from_reader(huge.as_slice()).is_err());
        assert!(read_secret_from_reader("   \n".as_bytes()).is_err());

        // New voucher reconcile + billing stdin commands default to dry_run=true.
        for (argv, expected_act, expected_dry) in [
            (
                vec!["monarr", "myc", "voucher", "reconcile"],
                "voucher_reconcile",
                true,
            ),
            (
                vec!["monarr", "myc", "voucher", "reconcile", "--execute"],
                "voucher_reconcile",
                false,
            ),
            (
                vec![
                    "monarr",
                    "myc",
                    "billing",
                    "activate-seat",
                    "--ticket-stdin",
                ],
                "billing_activate_seat",
                true,
            ),
            (
                vec![
                    "monarr",
                    "myc",
                    "billing",
                    "confirm-activation",
                    "--proof-stdin",
                    "--execute",
                ],
                "billing_confirm_activation",
                false,
            ),
        ] {
            let parsed = Wrapper::try_parse_from(argv).unwrap();
            let TestCmd::Mycelium(args) = parsed.cmd;
            let (act, body) = exclusive(&args.action);
            assert_eq!(act, expected_act);
            assert_eq!(body["dry_run"], expected_dry);
        }
        assert!(Wrapper::try_parse_from(["monarr", "myc", "billing", "activate-seat"]).is_err());
        assert!(
            Wrapper::try_parse_from(["monarr", "myc", "billing", "confirm-activation"]).is_err()
        );
    }
}
