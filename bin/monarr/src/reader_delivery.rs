use anyhow::{anyhow, bail, ensure, Result};
#[cfg(feature = "media-books")]
use monarr_arr::domains::reader_calibre::ReaderCalibreContentServer;
use monarr_arr::domains::reader_delivery::{
    ReaderDelivery, ReaderDeliveryOutcome, ReaderDeliveryRequest, ReaderHoldReason, ReaderProduct,
    ReaderTarget,
};
use monarr_arr::domains::reader_http::{
    ReaderHttpConfig, ReaderHttpTransport, ReaderTransportScope,
};
use monarr_arr::domains::reader_observation::ReaderExpectation;
use monarr_core::{
    CatalogNode, CatalogNodeKind, MediaKind, ModuleId, MonarrConfig, MonarrError, SecretString,
};
use monarr_db::{Database, DatabaseOpenOptions, MediaFileDetailsRow, ReaderDeliveryAction};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Debug, clap::Args)]
pub(crate) struct ReaderDeliveryArgs {
    #[arg(long)]
    file_id: String,
    #[arg(long)]
    sha256: String,
    #[arg(long)]
    principal: String,
    #[arg(long)]
    instance: String,
    #[arg(long)]
    identity: String,
    #[arg(long)]
    edition: Option<String>,
    #[arg(long)]
    origin: Option<String>,
    #[arg(long)]
    token_stdin: bool,
    #[arg(long)]
    allow_library_scan: bool,
    #[arg(long, conflicts_with = "loopback_fixture")]
    allow_private_lan: bool,
    #[arg(long, conflicts_with = "allow_private_lan")]
    loopback_fixture: bool,
    #[command(subcommand)]
    product: ReaderDeliveryProduct,
}

#[derive(Clone, Debug, clap::Subcommand)]
pub(crate) enum ReaderDeliveryProduct {
    /// Add a missing EPUB to an existing Calibre Content Server book.
    #[cfg(feature = "media-books")]
    Calibre {
        /// Server library ID, not a local filesystem path.
        #[arg(long)]
        library: String,
        #[arg(long)]
        book_id: u64,
        #[arg(long)]
        identifier_key: String,
        #[arg(long)]
        identifier_value: String,
        /// Opt in to one upload. A pending claim is only read back.
        #[arg(long)]
        allow_add_format: bool,
    },
    Komga {
        #[arg(long)]
        library: String,
        #[arg(long)]
        series: String,
        #[arg(long)]
        book: String,
        #[arg(long)]
        page_count: u32,
        #[arg(long)]
        saved_page: u32,
    },
    Audiobookshelf {
        #[arg(long)]
        library: String,
        #[arg(long)]
        item: String,
        #[arg(long)]
        duration_ms: u64,
        #[arg(long)]
        progress_ms: u64,
    },
}

pub(crate) async fn run(config_path: &Path, args: ReaderDeliveryArgs) -> Result<serde_json::Value> {
    let is_deliver = validate_mode_flags(&args)?;
    let cfg = crate::offline_input::load_existing_config(config_path)?;
    let token = if args.origin.is_some() {
        ensure!(args.token_stdin, "--origin requires --token-stdin");
        Some(crate::offline_input::read_token_from_stdin_bounded()?)
    } else {
        None
    };

    let db_path = cfg.resolved_db_path();
    crate::offline_input::ensure_existing_db_file(&db_path)?;

    let db = if is_deliver {
        Database::open(&db_path).map_err(|_| anyhow!("failed opening database"))?
    } else {
        Database::open_with_options(
            &db_path,
            DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: false,
            },
        )
        .map_err(|_| anyhow!("failed opening read-only database"))?
    };

    execute_with_db(&cfg, &db, args, token).await
}

async fn execute_with_db(
    cfg: &MonarrConfig,
    db: &Database,
    args: ReaderDeliveryArgs,
    token: Option<SecretString>,
) -> Result<serde_json::Value> {
    let is_deliver = validate_mode_flags(&args)?;
    let revision = parse_sha256(&args.sha256)?;
    let expectation = build_expectation(&args.product)?;
    let product = ReaderProduct::from(&expectation);
    ensure_product_enabled(cfg, product)?;

    ensure!(is_canonical_ident(&args.file_id), "invalid --file-id");
    ensure!(is_canonical_ident(&args.principal), "invalid --principal");
    ensure!(is_canonical_ident(&args.instance), "invalid --instance");
    ensure!(is_canonical_ident(&args.identity), "invalid --identity");
    if let Some(ref edition) = args.edition {
        ensure!(is_canonical_ident(edition), "invalid --edition");
    }

    let instance = match &args.product {
        #[cfg(feature = "media-books")]
        ReaderDeliveryProduct::Calibre { library, .. } => {
            ReaderCalibreContentServer::scoped_instance(&args.instance, library)?
        }
        _ => args.instance.clone(),
    };
    let target = ReaderTarget::from_expectation(
        &args.principal,
        &instance,
        args.edition.clone(),
        &args.identity,
        &expectation,
    );
    ensure!(target.has_complete_identity(), "incomplete reader target");

    let item = db
        .get_catalog_item(&args.identity)
        .await
        .map_err(|_| anyhow!("failed loading catalog item"))?
        .ok_or_else(|| anyhow!("catalog item not found"))?;
    ensure!(
        !item.status.trim().eq_ignore_ascii_case("retired"),
        "catalog item is retired"
    );
    ensure!(
        product_accepts_kind(product, item.kind),
        "catalog item kind is incompatible with reader product"
    );

    let file = db
        .verified_media_file(&args.file_id)
        .await
        .map_err(|_| anyhow!("failed verifying media file"))?
        .ok_or_else(|| anyhow!("media file is missing or unverified"))?;
    ensure!(
        file.catalog_item_id == item.id,
        "media file does not belong to catalog item"
    );

    if let Some(ref edition_id) = args.edition {
        let nodes = db
            .list_catalog_nodes(&item.id)
            .await
            .map_err(|_| anyhow!("failed loading catalog nodes"))?;
        let details = db
            .get_media_file_details(&file.id)
            .await
            .map_err(|_| anyhow!("failed loading media file details"))?;
        validate_edition_association(edition_id, &nodes, details.as_ref())?;
    }

    if !is_deliver {
        let state = match db
            .reader_delivery_status(&file.id, target.digest(), revision)
            .await
            .map_err(|_| anyhow!("media file revision or publication is not committed"))?
        {
            None | Some(ReaderDeliveryAction::SendOnce) => "unsent",
            Some(ReaderDeliveryAction::ReadBack) => "readback_required",
            Some(ReaderDeliveryAction::Confirmed) => "confirmed",
        };
        return Ok(json!({
            "action": "status",
            "state": state,
        }));
    }

    ensure!(
        !cfg.general.lock_runtime_mutations,
        "reader delivery writes are locked"
    );
    let origin = args
        .origin
        .ok_or_else(|| anyhow!("--origin is required for delivery"))?;
    let token = token.ok_or_else(|| anyhow!("--token-stdin is required for delivery"))?;
    let scope = transport_scope(args.allow_private_lan, args.loopback_fixture);

    let request = ReaderDeliveryRequest {
        media_file_id: file.id,
        revision: Some(revision),
        target,
        expectation,
    };

    let outcome = match args.product {
        #[cfg(feature = "media-books")]
        ReaderDeliveryProduct::Calibre {
            allow_add_format, ..
        } => {
            let server =
                ReaderCalibreContentServer::new(db.clone(), &request, &origin, token, scope)
                    .map_err(sanitize_delivery_error)?
                    .with_add_format_opt_in(allow_add_format);
            ReaderDelivery::new(db.clone(), server)
                .deliver(&request)
                .await
        }
        ReaderDeliveryProduct::Komga { .. } | ReaderDeliveryProduct::Audiobookshelf { .. } => {
            let http_cfg = if product == ReaderProduct::Komga {
                ReaderHttpConfig::komga(&args.principal, &instance, origin, token, scope)
            } else {
                ReaderHttpConfig::audiobookshelf(&args.principal, &instance, origin, token, scope)
            }
            .with_library_scan_opt_in(args.allow_library_scan)
            .with_pinned_identity(&args.identity);
            let transport = ReaderHttpTransport::new(http_cfg)
                .map_err(|_| anyhow!("reader delivery transport configuration rejected"))?;
            ReaderDelivery::new(db.clone(), transport)
                .deliver(&request)
                .await
        }
    }
    .map_err(sanitize_delivery_error)?;

    let state = match outcome {
        ReaderDeliveryOutcome::Confirmed => "confirmed",
        ReaderDeliveryOutcome::ReadbackMismatch => "readback_mismatch",
        ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity) => {
            bail!("reader delivery held: unknown identity")
        }
        ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownRevision) => {
            bail!("reader delivery held: unknown revision")
        }
    };

    Ok(json!({
        "action": "deliver",
        "state": state,
    }))
}

fn validate_mode_flags(args: &ReaderDeliveryArgs) -> Result<bool> {
    #[cfg(feature = "media-books")]
    if let ReaderDeliveryProduct::Calibre {
        allow_add_format, ..
    } = &args.product
    {
        ensure!(
            !args.allow_library_scan,
            "Calibre does not use library scans"
        );
        ensure!(
            !*allow_add_format || args.origin.is_some(),
            "--allow-add-format requires --origin"
        );
    }
    ensure!(
        !(args.allow_private_lan && args.loopback_fixture),
        "--allow-private-lan and --loopback-fixture are mutually exclusive"
    );
    if args.origin.is_some() {
        ensure!(args.token_stdin, "--origin requires --token-stdin");
        Ok(true)
    } else {
        ensure!(
            !args.token_stdin
                && !args.allow_library_scan
                && !args.allow_private_lan
                && !args.loopback_fixture,
            "network flags require --origin"
        );
        Ok(false)
    }
}

fn transport_scope(allow_private_lan: bool, loopback_fixture: bool) -> ReaderTransportScope {
    if loopback_fixture {
        ReaderTransportScope::LoopbackFixture
    } else if allow_private_lan {
        ReaderTransportScope::HttpsPrivateLan
    } else {
        ReaderTransportScope::HttpsPublic
    }
}

fn sanitize_delivery_error(err: MonarrError) -> anyhow::Error {
    match err {
        MonarrError::Policy(_) => anyhow!("reader delivery rejected by policy"),
        MonarrError::Network(_) => anyhow!("reader delivery network request failed"),
        MonarrError::Config(_) => anyhow!("reader delivery configuration invalid"),
        MonarrError::Database(_) => anyhow!("reader delivery database operation failed"),
        _ => anyhow!("reader delivery failed"),
    }
}

fn is_canonical_ident(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

fn parse_sha256(raw: &str) -> Result<[u8; 32]> {
    ensure!(
        raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()),
        "--sha256 must be 64 hex characters"
    );
    let bytes = hex::decode(raw).map_err(|_| anyhow!("invalid --sha256 hex"))?;
    let digest: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("--sha256 must decode to 32 bytes"))?;
    ensure!(digest != [0u8; 32], "--sha256 must not be all zeros");
    Ok(digest)
}

fn build_expectation(product: &ReaderDeliveryProduct) -> Result<ReaderExpectation> {
    match product {
        #[cfg(feature = "media-books")]
        ReaderDeliveryProduct::Calibre {
            book_id,
            identifier_key,
            identifier_value,
            ..
        } => {
            let expectation = ReaderExpectation::Calibre {
                book_id: *book_id,
                identifier_key: identifier_key.clone(),
                identifier_value: identifier_value.clone(),
                format: "EPUB".to_owned(),
            };
            ensure!(
                *book_id > 0
                    && is_canonical_ident(identifier_key)
                    && is_canonical_ident(identifier_value),
                "invalid Calibre book or identifier"
            );
            Ok(expectation)
        }
        ReaderDeliveryProduct::Komga {
            library,
            series,
            book,
            page_count,
            saved_page,
        } => {
            ensure!(
                is_canonical_ident(library)
                    && is_canonical_ident(series)
                    && is_canonical_ident(book),
                "invalid komga identifiers"
            );
            ensure!(
                *page_count > 0 && *saved_page > 0 && *saved_page <= *page_count,
                "invalid komga page_count or saved_page"
            );
            Ok(ReaderExpectation::Komga {
                library: library.clone(),
                series: series.clone(),
                book: book.clone(),
                page_count: *page_count,
                saved_page: *saved_page,
            })
        }
        ReaderDeliveryProduct::Audiobookshelf {
            library,
            item,
            duration_ms,
            progress_ms,
        } => {
            ensure!(
                is_canonical_ident(library) && is_canonical_ident(item),
                "invalid audiobookshelf identifiers"
            );
            ensure!(
                *duration_ms > 0 && *progress_ms <= *duration_ms,
                "invalid audiobookshelf duration_ms or progress_ms"
            );
            Ok(ReaderExpectation::Audiobookshelf {
                library: library.clone(),
                item: item.clone(),
                duration_ms: *duration_ms,
                progress_ms: *progress_ms,
            })
        }
    }
}

fn ensure_product_enabled(cfg: &MonarrConfig, product: ReaderProduct) -> Result<()> {
    match product {
        ReaderProduct::Komga => {
            ensure!(
                cfg!(feature = "media-illustrated"),
                "komga reader delivery requires 'media-illustrated' feature"
            );
            ensure!(
                cfg.modules.is_enabled(ModuleId::MediaIllustrated),
                "media-illustrated module is disabled in configuration"
            );
        }
        ReaderProduct::Audiobookshelf | ReaderProduct::Calibre => {
            ensure!(
                cfg!(feature = "media-books"),
                "book reader delivery requires 'media-books' feature"
            );
            ensure!(
                cfg.modules.is_enabled(ModuleId::MediaBooks),
                "media-books module is disabled in configuration"
            );
        }
    }
    Ok(())
}

fn product_accepts_kind(product: ReaderProduct, kind: MediaKind) -> bool {
    match product {
        ReaderProduct::Komga => matches!(kind, MediaKind::Comic | MediaKind::Manga),
        ReaderProduct::Audiobookshelf => matches!(kind, MediaKind::Audiobook),
        ReaderProduct::Calibre => matches!(kind, MediaKind::Book),
    }
}

fn node_edition_id(node: &CatalogNode) -> Option<&str> {
    node.domain_meta
        .get("edition_id")
        .or_else(|| node.domain_meta.get("edition"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn validate_edition_association(
    edition_id: &str,
    nodes: &[CatalogNode],
    details: Option<&MediaFileDetailsRow>,
) -> Result<()> {
    let nodes_by_id: HashMap<&str, &CatalogNode> =
        nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let target_node = nodes_by_id
        .get(edition_id)
        .ok_or_else(|| anyhow!("edition node not found for catalog item"))?;
    let details = details.ok_or_else(|| anyhow!("media file has no proven edition association"))?;

    if let Some(detail_edition) = details
        .edition
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(
            detail_edition == edition_id,
            "media file edition conflicts with requested edition"
        );
    }

    let mut matched = details
        .edition
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| s == edition_id);

    for nid in &details.node_ids {
        let Some(node) = nodes_by_id.get(nid.as_str()) else {
            bail!("media file references unknown catalog node");
        };
        if node.id == edition_id {
            matched = true;
            continue;
        }
        if target_node.node_kind == CatalogNodeKind::Edition {
            let parent_match = node.parent_node_id.as_deref().map(str::trim) == Some(edition_id);
            let meta_match = node_edition_id(node) == Some(edition_id);
            ensure!(
                parent_match || meta_match,
                "media file node association conflicts with requested edition"
            );
            matched = true;
        } else {
            bail!("media file node association does not match requested edition");
        }
    }

    ensure!(
        matched,
        "media file is not associated with requested edition"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use clap::Parser;
    use monarr_core::{CatalogItem, MonarrEvent, NodeStatus};
    use monarr_db::MediaFileEntry;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: TestCmd,
    }

    #[derive(clap::Subcommand)]
    enum TestCmd {
        ReaderDelivery(ReaderDeliveryArgs),
    }

    #[test]
    fn cli_parses_nested_product_after_shared_flags() {
        let parsed = TestCli::try_parse_from([
            "monarr",
            "reader-delivery",
            "--file-id",
            "file-1",
            "--sha256",
            &"a".repeat(64),
            "--principal",
            "user-1",
            "--instance",
            "komga-main",
            "--identity",
            "item-1",
            "komga",
            "--library",
            "lib-1",
            "--series",
            "ser-1",
            "--book",
            "book-1",
            "--page-count",
            "24",
            "--saved-page",
            "12",
        ])
        .unwrap();
        let TestCmd::ReaderDelivery(args) = parsed.cmd;
        assert_eq!(args.file_id, "file-1");
        assert!(matches!(args.product, ReaderDeliveryProduct::Komga { .. }));

        let parsed_abs = TestCli::try_parse_from([
            "monarr",
            "reader-delivery",
            "--file-id",
            "file-abs-1",
            "--sha256",
            &"b".repeat(64),
            "--principal",
            "user-1",
            "--instance",
            "abs-main",
            "--identity",
            "item-abs-1",
            "audiobookshelf",
            "--library",
            "lib-abs",
            "--item",
            "abs-item-1",
            "--duration-ms",
            "120000",
            "--progress-ms",
            "45000",
        ])
        .unwrap();
        let TestCmd::ReaderDelivery(abs_args) = parsed_abs.cmd;
        assert_eq!(abs_args.file_id, "file-abs-1");
        assert!(matches!(
            abs_args.product,
            ReaderDeliveryProduct::Audiobookshelf {
                ref library,
                ref item,
                duration_ms: 120_000,
                progress_ms: 45_000,
            } if library == "lib-abs" && item == "abs-item-1"
        ));
    }

    #[test]
    #[cfg(feature = "media-books")]
    fn native_calibre_delivery_requires_explicit_scope_and_approval() -> Result<()> {
        let parsed = TestCli::try_parse_from([
            "monarr",
            "reader-delivery",
            "--file-id",
            "file-1",
            "--sha256",
            &"c".repeat(64),
            "--principal",
            "user-1",
            "--instance",
            "books",
            "--identity",
            "item-1",
            "--origin",
            "https://books.example.org",
            "--token-stdin",
            "calibre",
            "--library",
            "Books",
            "--book-id",
            "42",
            "--identifier-key",
            "isbn",
            "--identifier-value",
            "123",
            "--allow-add-format",
        ])?;
        let TestCmd::ReaderDelivery(mut args) = parsed.cmd;
        assert!(validate_mode_flags(&args)?);
        assert!(matches!(
            build_expectation(&args.product)?,
            ReaderExpectation::Calibre { book_id: 42, format, .. } if format == "EPUB"
        ));
        args.allow_library_scan = true;
        assert!(validate_mode_flags(&args).is_err());
        args.allow_library_scan = false;
        args.origin = None;
        args.token_stdin = false;
        assert!(validate_mode_flags(&args).is_err());
        Ok(())
    }

    #[test]
    fn validates_sha256_and_mode_flags() {
        assert!(parse_sha256(&"0".repeat(64)).is_err());
        assert!(parse_sha256("abcd").is_err());
        assert!(parse_sha256(&"a".repeat(64)).is_ok());

        let mut args = ReaderDeliveryArgs {
            file_id: "f1".into(),
            sha256: "a".repeat(64),
            principal: "u1".into(),
            instance: "inst1".into(),
            identity: "item1".into(),
            edition: None,
            origin: None,
            token_stdin: true,
            allow_library_scan: false,
            allow_private_lan: false,
            loopback_fixture: false,
            product: ReaderDeliveryProduct::Audiobookshelf {
                library: "lib".into(),
                item: "it".into(),
                duration_ms: 1000,
                progress_ms: 500,
            },
        };
        assert!(validate_mode_flags(&args).is_err());

        args.origin = Some("https://reader.example".into());
        assert!(validate_mode_flags(&args).unwrap());

        args.token_stdin = false;
        assert!(validate_mode_flags(&args).is_err());

        args.token_stdin = true;
        args.allow_private_lan = true;
        args.loopback_fixture = true;
        assert!(validate_mode_flags(&args).is_err());

        for (duration_ms, progress_ms) in [(1000, 0), (1000, 1000)] {
            assert!(matches!(
                build_expectation(&ReaderDeliveryProduct::Audiobookshelf {
                    library: "lib".into(),
                    item: "it".into(),
                    duration_ms,
                    progress_ms,
                }),
                Ok(ReaderExpectation::Audiobookshelf {
                    duration_ms: d,
                    progress_ms: p,
                    ..
                }) if d == duration_ms && p == progress_ms
            ));
        }

        for (library, item, duration_ms, progress_ms) in [
            ("lib", "it", 0, 0),
            ("lib", "it", 1000, 1001),
            ("", "it", 1000, 0),
            ("lib", " it ", 1000, 0),
        ] {
            assert!(build_expectation(&ReaderDeliveryProduct::Audiobookshelf {
                library: library.into(),
                item: item.into(),
                duration_ms,
                progress_ms,
            })
            .is_err());
        }
    }

    #[cfg(unix)]
    async fn seed_imported_media(
        db: &Database,
        root: &Path,
        item_id: &str,
        file_id: &str,
        filename: &str,
        kind: MediaKind,
    ) -> Result<(MediaFileEntry, String)> {
        let item_dir = root.join(item_id);
        std::fs::create_dir_all(&item_dir)?;
        let file_path = item_dir.join(filename);
        std::fs::write(&file_path, b"media-bytes")?;
        let meta = std::fs::metadata(&file_path)?;
        let mut file = MediaFileEntry::discovered(item_id, file_path.clone(), &meta);
        file.id = file_id.into();

        let now = Utc::now();
        let item = CatalogItem {
            id: item_id.into(),
            kind,
            title: item_id.into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.register_verified_media(&[item], vec![file.clone()])
            .await?;
        let rev = Database::capture_media_revision(&file).await?;
        db.record_import_event(&MonarrEvent::FileImported {
            media_file_id: Some(file.id.clone()),
            catalog_item_id: item_id.into(),
            kind,
            source_path: file_path.clone(),
            dest_path: file_path,
            hardlinked: false,
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            season: None,
            episode: None,
            custom_format_score: None,
            at: file.imported_at,
        })
        .await?;
        db.finish_import_effect(&file.id, "done", None).await?;
        Ok((file, rev.sha256()))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_and_locked_deliver_validation_regression() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let (file, comic_sha256) = seed_imported_media(
            &db,
            dir.path(),
            "comic-1",
            "file-comic-1",
            "issue1.cbz",
            MediaKind::Comic,
        )
        .await?;
        let now = Utc::now();

        let mut cfg = MonarrConfig::default();
        cfg.modules.illustrated_catalog = true;
        cfg.modules.book_catalog = true;

        let base_args = ReaderDeliveryArgs {
            file_id: file.id.clone(),
            sha256: comic_sha256,
            principal: "user-1".into(),
            instance: "komga-1".into(),
            identity: "comic-1".into(),
            edition: None,
            origin: None,
            token_stdin: false,
            allow_library_scan: false,
            allow_private_lan: false,
            loopback_fixture: false,
            product: ReaderDeliveryProduct::Komga {
                library: "lib-1".into(),
                series: "ser-1".into(),
                book: "book-1".into(),
                page_count: 20,
                saved_page: 5,
            },
        };

        if cfg!(feature = "media-illustrated") {
            let status = execute_with_db(&cfg, &db, base_args.clone(), None).await?;
            assert_eq!(status, json!({"action": "status", "state": "unsent"}));

            let mut locked_cfg = cfg.clone();
            locked_cfg.general.lock_runtime_mutations = true;
            let mut deliver_args = base_args.clone();
            deliver_args.origin = Some("http://127.0.0.1:9999".into());
            deliver_args.token_stdin = true;
            deliver_args.loopback_fixture = true;
            let err = execute_with_db(
                &locked_cfg,
                &db,
                deliver_args,
                Some(SecretString::new("secret-token")),
            )
            .await
            .unwrap_err();
            assert!(!err.to_string().contains("secret-token"));
            assert!(!err.to_string().contains("127.0.0.1"));
        }

        if cfg!(feature = "media-books") {
            let mut wrong_product = base_args;
            wrong_product.product = ReaderDeliveryProduct::Audiobookshelf {
                library: "lib-1".into(),
                item: "item-1".into(),
                duration_ms: 1000,
                progress_ms: 100,
            };
            assert!(execute_with_db(&cfg, &db, wrong_product, None)
                .await
                .is_err());
        }

        let (abs_file, abs_sha256) = seed_imported_media(
            &db,
            dir.path(),
            "audiobook-1",
            "file-audiobook-1",
            "book1.m4b",
            MediaKind::Audiobook,
        )
        .await?;
        let abs_args = ReaderDeliveryArgs {
            file_id: abs_file.id,
            sha256: abs_sha256,
            principal: "user-1".into(),
            instance: "abs-1".into(),
            identity: "audiobook-1".into(),
            edition: None,
            origin: None,
            token_stdin: false,
            allow_library_scan: false,
            allow_private_lan: false,
            loopback_fixture: false,
            product: ReaderDeliveryProduct::Audiobookshelf {
                library: "lib-abs".into(),
                item: "abs-item-1".into(),
                duration_ms: 1000,
                progress_ms: 250,
            },
        };

        if cfg!(feature = "media-books") {
            let status = execute_with_db(&cfg, &db, abs_args.clone(), None).await?;
            assert_eq!(status, json!({"action": "status", "state": "unsent"}));

            let mut disabled_books_cfg = cfg.clone();
            disabled_books_cfg.modules.book_catalog = false;
            let err = execute_with_db(&disabled_books_cfg, &db, abs_args.clone(), None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("media-books module is disabled"));
        }

        if cfg!(feature = "media-illustrated") {
            let mut wrong_komga = abs_args;
            wrong_komga.instance = "komga-1".into();
            wrong_komga.product = ReaderDeliveryProduct::Komga {
                library: "lib-1".into(),
                series: "ser-1".into(),
                book: "book-1".into(),
                page_count: 20,
                saved_page: 5,
            };
            let err = execute_with_db(&cfg, &db, wrong_komga, None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("incompatible with reader product"));
        }

        let ed_node = CatalogNode {
            id: "ed-1".into(),
            catalog_item_id: "comic-1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: "First".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let details = MediaFileDetailsRow {
            media_file_id: file.id.clone(),
            node_ids: vec!["ed-1".into()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-1".into()),
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        };
        assert!(validate_edition_association(
            "ed-1",
            std::slice::from_ref(&ed_node),
            Some(&details)
        )
        .is_ok());
        assert!(validate_edition_association("ed-1", &[ed_node], None).is_err());
        Ok(())
    }
}
