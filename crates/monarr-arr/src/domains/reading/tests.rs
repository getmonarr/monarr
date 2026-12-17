use super::*;
use monarr_core::NodeStatus;
use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
use std::fs;
use std::path::Component;

fn make_reading_item(id: &str, kind: MediaKind, root: &Path, monitored: bool) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.to_string(),
        kind,
        title: format!("Title {id}"),
        year: Some(2024),
        external_id: None,
        monitored,
        quality_profile: "default".to_string(),
        root_path: root.to_path_buf(),
        status: "wanted".to_string(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn make_reading_node(
    id: &str,
    item_id: &str,
    parent_node_id: Option<&str>,
    node_kind: CatalogNodeKind,
    index_number: Option<i32>,
    secondary_index: Option<i32>,
    monitored: bool,
    domain_meta: serde_json::Value,
) -> CatalogNode {
    let now = Utc::now();
    CatalogNode {
        id: id.to_string(),
        catalog_item_id: item_id.to_string(),
        parent_node_id: parent_node_id.map(ToOwned::to_owned),
        node_kind,
        index_number,
        secondary_index,
        title: format!("Node {id}"),
        monitored,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta,
        created_at: now,
        updated_at: now,
    }
}

#[cfg(feature = "media-books")]
#[test]
fn reading_catalog_books_rejects_missing_or_ambiguous_edition_and_validates_parent_language() {
    let item = make_reading_item("book-1", MediaKind::Book, Path::new("/books/book-1"), true);
    let work_parent = make_reading_node(
        "work-1",
        &item.id,
        None,
        CatalogNodeKind::Work,
        None,
        None,
        true,
        json!({}),
    );

    // Valid book edition with explicit edition_id, parent work, and language.
    let valid_edition = make_reading_node(
        "ed-node-1",
        &item.id,
        Some("work-1"),
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({ "edition_id": "ed-epub-en", "language": "en" }),
    );
    let occs = ReadingDomain::books()
        .occurrences(&item, &[work_parent.clone(), valid_edition])
        .unwrap();
    assert_eq!(occs.len(), 1);
    assert_eq!(occs[0].edition_id, "ed-epub-en");
    assert_eq!(occs[0].medium, 1);
    assert_eq!(occs[0].position, 1);

    // Missing edition identity rejected.
    let missing_edition = make_reading_node(
        "ed-node-missing",
        &item.id,
        Some("work-1"),
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({ "language": "en" }),
    );
    assert!(ReadingDomain::books()
        .occurrences(&item, &[work_parent.clone(), missing_edition])
        .is_err());

    // Ambiguous edition (edition_id != edition) rejected.
    let ambiguous_edition = make_reading_node(
        "ed-node-ambig",
        &item.id,
        Some("work-1"),
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({ "edition_id": "ed-1", "edition": "ed-2", "language": "en" }),
    );
    assert!(ReadingDomain::books()
        .occurrences(&item, &[work_parent.clone(), ambiguous_edition])
        .is_err());

    // Ambiguous editions array rejected.
    let multi_editions = make_reading_node(
        "ed-node-multi",
        &item.id,
        Some("work-1"),
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({ "edition_id": "ed-1", "editions": ["ed-1", "ed-2"] }),
    );
    assert!(ReadingDomain::books()
        .occurrences(&item, &[work_parent, multi_editions])
        .is_err());

    // Cross-domain and adult kinds rejected.
    let comic_item = make_reading_item("comic-1", MediaKind::Comic, Path::new("/comics"), true);
    assert!(ReadingDomain::books()
        .occurrences(&comic_item, &[])
        .is_err());
    let adult_item = make_reading_item("adult-1", MediaKind::Adult, Path::new("/adult"), true);
    assert!(ReadingDomain::books()
        .occurrences(&adult_item, &[])
        .is_err());
}

#[cfg(feature = "media-illustrated")]
#[test]
fn reading_catalog_illustrated_rejects_missing_parent_ambiguous_edition_and_language() {
    let item = make_reading_item("manga-1", MediaKind::Manga, Path::new("/manga/m1"), true);
    let edition_parent = make_reading_node(
        "ed-viz",
        &item.id,
        None,
        CatalogNodeKind::Edition,
        None,
        None,
        true,
        json!({}),
    );

    // Valid manga chapter under Edition parent.
    let ch1 = make_reading_node(
        "ch-1",
        &item.id,
        Some("ed-viz"),
        CatalogNodeKind::Chapter,
        Some(1),
        Some(1),
        true,
        json!({ "language": "en" }),
    );
    let occs = ReadingDomain::illustrated()
        .occurrences(&item, &[edition_parent.clone(), ch1])
        .unwrap();
    assert_eq!(occs.len(), 1);
    assert_eq!(occs[0].edition_id, "ed-viz");

    // Conflicting edition_id vs Edition parent_node_id rejected as ambiguous.
    let conflict_ch = make_reading_node(
        "ch-conflict",
        &item.id,
        Some("ed-viz"),
        CatalogNodeKind::Chapter,
        Some(1),
        Some(1),
        true,
        json!({ "edition_id": "ed-other", "language": "en" }),
    );
    assert!(ReadingDomain::illustrated()
        .occurrences(&item, &[edition_parent.clone(), conflict_ch])
        .is_err());

    // Missing parent node in hierarchy rejected by CatalogCoverage::validate_targets.
    let orphan_ch = make_reading_node(
        "ch-orphan",
        &item.id,
        Some("ed-missing-parent"),
        CatalogNodeKind::Chapter,
        Some(1),
        Some(1),
        true,
        json!({ "edition_id": "ed-missing-parent" }),
    );
    assert!(ReadingDomain::illustrated()
        .occurrences(&item, &[orphan_ch])
        .is_err());

    // Ambiguous languages array rejected.
    let ambig_lang = make_reading_node(
        "ch-lang",
        &item.id,
        Some("ed-viz"),
        CatalogNodeKind::Chapter,
        Some(2),
        Some(1),
        true,
        json!({ "language": "en", "languages": ["en", "ja"] }),
    );
    assert!(ReadingDomain::illustrated()
        .occurrences(&item, &[edition_parent, ambig_lang])
        .is_err());
}

#[cfg(feature = "media-books")]
#[test]
fn reading_catalog_conservative_acquisition_gate_and_safe_import_path() {
    let mut item = make_reading_item("book-safe", MediaKind::Book, Path::new("/books"), true);
    item.title = "../../etc/passwd".to_string();
    let node = make_reading_node(
        "ed-1",
        &item.id,
        None,
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({ "edition_id": "../ed-1", "language": "en" }),
    );

    let score = ReadingDomain::books().evaluate_candidate("Book (2024) EPUB", "default", &item);
    assert!(!score.accepted);
    assert!(!score.cutoff_met);

    let gate = ReadingDomain::books().release_gate(&item, Some(&node));
    assert!(matches!(gate, ReleaseGateStatus::Blocked { .. }));

    let planned = ReadingDomain::books().plan_import_path(
        &item,
        Some(&node),
        Path::new("/tmp/book.epub"),
        "EPUB",
    );
    assert!(planned.starts_with(&item.root_path));
    assert!(!planned.components().any(|c| c == Component::ParentDir));
}

#[cfg(all(feature = "media-books", feature = "media-illustrated", unix))]
#[tokio::test]
async fn reading_catalog_real_db_isolation_between_books_and_illustrated() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("reading-isolation.sqlite"))?;
    let books_root = dir.path().join("books-lib");
    let illustrated_root = dir.path().join("illustrated-lib");
    fs::create_dir_all(&books_root)?;
    fs::create_dir_all(&illustrated_root)?;

    let book_item = make_reading_item("book-iso-1", MediaKind::Book, &books_root, true);
    let audio_item = make_reading_item("audio-iso-1", MediaKind::Audiobook, &books_root, true);
    let comic_item = make_reading_item("comic-iso-1", MediaKind::Comic, &illustrated_root, true);
    let manga_item = make_reading_item("manga-iso-1", MediaKind::Manga, &illustrated_root, true);

    for item in [&book_item, &audio_item, &comic_item, &manga_item] {
        db.upsert_catalog_item(item).await?;
    }

    let book_node = make_reading_node(
        "book-ed-1",
        &book_item.id,
        None,
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({ "edition_id": "ed-epub", "language": "en" }),
    );
    let audio_node = make_reading_node(
        "audio-ch-1",
        &audio_item.id,
        None,
        CatalogNodeKind::Chapter,
        Some(1),
        Some(1),
        true,
        json!({ "edition_id": "ed-m4b", "language": "en" }),
    );
    let comic_node = make_reading_node(
        "comic-iss-1",
        &comic_item.id,
        None,
        CatalogNodeKind::Issue,
        Some(1),
        Some(1),
        true,
        json!({ "edition_id": "ed-cbz", "language": "en" }),
    );
    let manga_node = make_reading_node(
        "manga-ch-1",
        &manga_item.id,
        None,
        CatalogNodeKind::Chapter,
        Some(1),
        Some(1),
        true,
        json!({ "edition_id": "ed-vol1", "language": "ja" }),
    );
    db.upsert_catalog_nodes_batch(&[
        book_node.clone(),
        audio_node.clone(),
        comic_node.clone(),
        manga_node.clone(),
    ])
    .await?;

    let book_path = books_root.join("book.epub");
    let comic_path = illustrated_root.join("issue01.cbz");
    fs::write(&book_path, b"epub-bytes")?;
    fs::write(&comic_path, b"cbz-bytes")?;

    let book_file =
        MediaFileEntry::discovered(&book_item.id, book_path.clone(), &fs::metadata(&book_path)?);
    let comic_file = MediaFileEntry::discovered(
        &comic_item.id,
        comic_path.clone(),
        &fs::metadata(&comic_path)?,
    );
    db.register_verified_media(std::slice::from_ref(&book_item), vec![book_file.clone()])
        .await?;
    db.register_verified_media(std::slice::from_ref(&comic_item), vec![comic_file.clone()])
        .await?;

    let now = Utc::now();
    db.upsert_media_file_details(&MediaFileDetailsRow {
        media_file_id: book_file.id.clone(),
        node_ids: vec![book_node.id.clone()],
        quality_json: json!({ "quality": "epub" }),
        custom_formats_json: json!([]),
        release_group: None,
        scene_name: None,
        edition: Some("ed-epub".to_string()),
        languages_json: json!(["en"]),
        original_file_path: None,
        updated_at: now,
    })
    .await?;
    db.upsert_media_file_details(&MediaFileDetailsRow {
        media_file_id: comic_file.id.clone(),
        node_ids: vec![comic_node.id.clone()],
        quality_json: json!({ "quality": "cbz" }),
        custom_formats_json: json!([]),
        release_group: None,
        scene_name: None,
        edition: Some("ed-cbz".to_string()),
        languages_json: json!(["en"]),
        original_file_path: None,
        updated_at: now,
    })
    .await?;

    let cancel = CancellationToken::new();
    let books_mod = ReadingCatalogModule::books(db.clone());
    let illustrated_mod = ReadingCatalogModule::illustrated(db.clone());

    books_mod.run_shadow_scan_pass(&cancel).await?;

    // Illustrated module state must remain completely untouched after books scan.
    assert_eq!(
        illustrated_mod.cursor().await?,
        ReadingScanCursor::default()
    );
    assert!(illustrated_mod.summary().await?.is_none());

    let books_summary = books_mod.summary().await?.unwrap();
    assert_eq!(books_summary.items_scanned, 2);
    assert_eq!(books_summary.complete_items, 1);
    assert_eq!(books_summary.incomplete_items, 1);
    assert_eq!(books_summary.covered_occurrences, 1);
    assert_eq!(books_summary.missing_occurrences, 1);
    assert_eq!(books_summary.by_kind["book"].complete_items, 1);
    assert_eq!(books_summary.by_kind["audiobook"].incomplete_items, 1);

    illustrated_mod.run_shadow_scan_pass(&cancel).await?;
    let ill_summary = illustrated_mod.summary().await?.unwrap();
    assert_eq!(ill_summary.items_scanned, 2);
    assert_eq!(ill_summary.complete_items, 1);
    assert_eq!(ill_summary.incomplete_items, 1);
    assert_eq!(ill_summary.by_kind["comic"].complete_items, 1);
    assert_eq!(ill_summary.by_kind["manga"].incomplete_items, 1);

    // Books summary remains isolated and unchanged.
    assert_eq!(books_mod.summary().await?.unwrap(), books_summary);

    // Cross-domain inspection is rejected.
    assert!(books_mod.inspect_item(&comic_item.id).await.is_err());
    assert!(illustrated_mod.inspect_item(&book_item.id).await.is_err());
    Ok(())
}

#[cfg(feature = "media-books")]
#[tokio::test]
async fn reading_catalog_disabled_cancellation_stops_without_advancing_cursor() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("cancel.sqlite"))?;
    let root = dir.path().join("books");
    fs::create_dir_all(&root)?;
    db.upsert_catalog_item(&make_reading_item("book-c1", MediaKind::Book, &root, true))
        .await?;

    let module = ReadingCatalogModule::books(db);
    let cancelled = CancellationToken::new();
    cancelled.cancel();

    let outcome = module.scan_next_page(&cancelled).await?;
    assert!(outcome.cancelled);
    assert!(!outcome.cycle_completed);
    assert!(outcome.scanned_item_ids.is_empty());
    assert_eq!(module.cursor().await?, ReadingScanCursor::default());
    assert!(module.summary().await?.is_none());

    module.run(cancelled).await?;
    assert!(module.summary().await?.is_none());
    Ok(())
}

#[cfg(feature = "media-books")]
#[tokio::test]
async fn reading_catalog_stable_per_kind_progress_after_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("restart.sqlite");
    let root = dir.path().join("books");
    fs::create_dir_all(&root)?;

    let db = Database::open(&db_path)?;
    let items = [
        make_reading_item("item-01", MediaKind::Book, &root, true),
        make_reading_item("item-02", MediaKind::Audiobook, &root, true),
        make_reading_item("item-03", MediaKind::Book, &root, true),
        make_reading_item("item-04", MediaKind::Audiobook, &root, true),
    ];
    for item in &items {
        db.upsert_catalog_item(item).await?;
        let node_kind = if item.kind == MediaKind::Book {
            CatalogNodeKind::Edition
        } else {
            CatalogNodeKind::Chapter
        };
        let node = make_reading_node(
            &format!("node-{}", item.id),
            &item.id,
            None,
            node_kind,
            Some(1),
            Some(1),
            true,
            json!({ "edition_id": "ed-1", "language": "en" }),
        );
        db.upsert_catalog_node(&node).await?;
    }

    let cancel = CancellationToken::new();
    let module = ReadingCatalogModule::books(db.clone()).with_page_size(2);

    let p1 = module.scan_next_page(&cancel).await?;
    assert_eq!(p1.scanned_item_ids, vec!["item-01", "item-02"]);
    assert!(!p1.cycle_completed);

    let mid_cursor = module.cursor().await?;
    assert_eq!(mid_cursor.after_id, "item-02");
    assert_eq!(mid_cursor.through_id.as_deref(), Some("item-04"));
    assert_eq!(mid_cursor.pages_scanned, 1);

    let mid_summary = module.summary().await?.unwrap();
    assert_eq!(mid_summary.by_kind["book"].items_scanned, 1);
    assert_eq!(mid_summary.by_kind["audiobook"].items_scanned, 1);
    drop(module);
    drop(db);

    // Reopen database and recreate module to simulate process restart.
    let db = Database::open(&db_path)?;
    let restarted = ReadingCatalogModule::books(db).with_page_size(2);
    let p2 = restarted.scan_next_page(&cancel).await?;
    assert_eq!(p2.scanned_item_ids, vec!["item-03", "item-04"]);
    assert!(p2.cycle_completed);

    assert_eq!(restarted.cursor().await?, ReadingScanCursor::default());
    let final_summary = restarted.summary().await?.unwrap();
    assert!(final_summary.cycle_completed);
    assert_eq!(final_summary.items_scanned, 4);
    assert_eq!(final_summary.by_kind["book"].items_scanned, 2);
    assert_eq!(final_summary.by_kind["book"].incomplete_items, 2);
    assert_eq!(final_summary.by_kind["book"].missing_occurrences, 2);
    assert_eq!(final_summary.by_kind["audiobook"].items_scanned, 2);
    assert_eq!(final_summary.by_kind["audiobook"].incomplete_items, 2);
    assert_eq!(final_summary.by_kind["audiobook"].missing_occurrences, 2);
    Ok(())
}

#[cfg(feature = "media-books")]
#[test]
fn reading_format_slot_separation_enforces_epub_pdf_vs_m4b_multipart_mp3() {
    // Valid ebook format slots stay strictly separated from each other and from audio formats.
    assert_eq!(
        validate_format_slot_separation(MediaKind::Book, Some("epub"), Some(Path::new("a.epub")))
            .unwrap(),
        Some(ReadingFormatSlot::Epub)
    );
    assert_eq!(
        validate_format_slot_separation(MediaKind::Book, Some("pdf"), Some(Path::new("a.pdf")))
            .unwrap(),
        Some(ReadingFormatSlot::Pdf)
    );
    assert!(validate_format_slot_separation(
        MediaKind::Book,
        Some("epub"),
        Some(Path::new("a.pdf")),
    )
    .is_err());
    assert!(validate_format_slot_separation(
        MediaKind::Book,
        Some("m4b"),
        Some(Path::new("a.m4b")),
    )
    .is_err());

    // Valid audiobook slots separate M4B from multi-file MP3 and reject ebooks.
    assert_eq!(
        validate_format_slot_separation(
            MediaKind::Audiobook,
            Some("m4b"),
            Some(Path::new("book.m4b")),
        )
        .unwrap(),
        Some(ReadingFormatSlot::M4b)
    );
    assert_eq!(
        validate_format_slot_separation(
            MediaKind::Audiobook,
            Some("multipart_mp3"),
            Some(Path::new("part01.mp3")),
        )
        .unwrap(),
        Some(ReadingFormatSlot::MultipartMp3)
    );
    assert!(validate_format_slot_separation(
        MediaKind::Audiobook,
        Some("m4b"),
        Some(Path::new("part01.mp3")),
    )
    .is_err());
    assert!(validate_format_slot_separation(
        MediaKind::Audiobook,
        Some("epub"),
        Some(Path::new("book.epub")),
    )
    .is_err());

    // Domain occurrences reject cross-medium format metadata fail-closed.
    let book_item = make_reading_item("book-slot", MediaKind::Book, Path::new("/books/s"), true);
    let bad_book_node = make_reading_node(
        "ed-bad",
        &book_item.id,
        None,
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({ "edition_id": "ed-bad", "language": "en", "format": "m4b" }),
    );
    assert!(ReadingDomain::books()
        .occurrences(&book_item, &[bad_book_node])
        .is_err());

    let audio_item = make_reading_item(
        "audio-slot",
        MediaKind::Audiobook,
        Path::new("/audiobooks/s"),
        true,
    );
    let bad_audio_node = make_reading_node(
        "ch-bad",
        &audio_item.id,
        None,
        CatalogNodeKind::Chapter,
        Some(1),
        None,
        true,
        json!({ "edition_id": "ed-audio", "language": "en", "format": "epub" }),
    );
    assert!(ReadingDomain::books()
        .occurrences(&audio_item, &[bad_audio_node])
        .is_err());
}

#[cfg(feature = "media-books")]
#[test]
fn reading_variant_isolation_ebook_never_satisfies_narrated_audiobook_or_mismatched_variant() {
    let target = ReadingVariantTarget {
        work_id: "ol-work-earthsea-1".to_string(),
        edition_id: Some("ed-audio-inglis".to_string()),
        medium: ReadingMedium::Audiobook,
        format_slot: Some(ReadingFormatSlot::M4b),
        language: "eng".to_string(),
        narrator: Some("Rob Inglis".to_string()),
        abridgement: Some(AbridgementKind::Unabridged),
        isbn13: None,
        asin: Some("B008505123".to_string()),
        expected_parts: Some(10),
    };

    let ebook_epub = ReadingVariantCandidate {
        work_id: "ol-work-earthsea-1".to_string(),
        edition_id: Some("ed-audio-inglis".to_string()),
        medium: ReadingMedium::Ebook,
        format_slot: Some(ReadingFormatSlot::Epub),
        language: Some("en".to_string()),
        narrator: Some("Rob Inglis".to_string()),
        abridgement: AbridgementKind::Unabridged,
        isbn13: Some("9780547773742".to_string()),
        asin: Some("B008505123".to_string()),
        part_count: Some(10),
        is_sample: false,
    };
    let ebook_pdf = ReadingVariantCandidate {
        format_slot: Some(ReadingFormatSlot::Pdf),
        ..ebook_epub.clone()
    };
    let wrong_lang = ReadingVariantCandidate {
        work_id: "ol-work-earthsea-1".to_string(),
        edition_id: Some("ed-audio-inglis".to_string()),
        medium: ReadingMedium::Audiobook,
        format_slot: Some(ReadingFormatSlot::M4b),
        language: Some("ger".to_string()),
        narrator: Some("Rob Inglis".to_string()),
        abridgement: AbridgementKind::Unabridged,
        isbn13: None,
        asin: Some("B008505123".to_string()),
        part_count: Some(10),
        is_sample: false,
    };
    let abridged = ReadingVariantCandidate {
        language: Some("en-US".to_string()),
        abridgement: AbridgementKind::Abridged,
        ..wrong_lang.clone()
    };
    let wrong_narrator = ReadingVariantCandidate {
        language: Some("en".to_string()),
        narrator: Some("Harlan Ellison".to_string()),
        ..wrong_lang.clone()
    };
    let sample_only = ReadingVariantCandidate {
        language: Some("en".to_string()),
        is_sample: true,
        ..wrong_lang.clone()
    };
    let missing_part = ReadingVariantCandidate {
        language: Some("en".to_string()),
        part_count: Some(9),
        ..wrong_lang.clone()
    };

    let non_matching = vec![
        ebook_epub.clone(),
        ebook_pdf,
        wrong_lang.clone(),
        abridged.clone(),
        wrong_narrator.clone(),
        sample_only.clone(),
        missing_part.clone(),
    ];
    assert!(
        !request_is_satisfied_by_available(&target, &non_matching),
        "ebooks or mismatched audiobook variants must NEVER satisfy a narrated audiobook request"
    );

    assert!(evaluate_variant_match(&target, &ebook_epub)
        .reasons
        .contains(&VariantMismatchReason::MediumMismatch));
    assert!(evaluate_variant_match(&target, &wrong_lang)
        .reasons
        .contains(&VariantMismatchReason::LanguageMismatch));
    assert!(evaluate_variant_match(&target, &abridged)
        .reasons
        .contains(&VariantMismatchReason::AbridgementMismatch));
    assert!(evaluate_variant_match(&target, &wrong_narrator)
        .reasons
        .contains(&VariantMismatchReason::NarratorMismatch));
    assert!(evaluate_variant_match(&target, &sample_only)
        .reasons
        .contains(&VariantMismatchReason::SampleRejected));
    assert!(evaluate_variant_match(&target, &missing_part)
        .reasons
        .contains(&VariantMismatchReason::PartCountMismatch));

    let exact_match = ReadingVariantCandidate {
        work_id: "ol-work-earthsea-1".to_string(),
        edition_id: Some("ED-AUDIO-INGLIS".to_string()),
        medium: ReadingMedium::Audiobook,
        format_slot: Some(ReadingFormatSlot::M4b),
        language: Some("en-US".to_string()),
        narrator: Some("  rob   inglis ".to_string()),
        abridgement: AbridgementKind::Unabridged,
        isbn13: None,
        asin: Some("b008505123".to_string()),
        part_count: Some(10),
        is_sample: false,
    };
    let mut with_match = non_matching;
    with_match.push(exact_match);
    assert!(request_is_satisfied_by_available(&target, &with_match));

    // Derive ReadingVariantTarget cleanly from CatalogItem + CatalogNode metadata.
    let audio_item = make_reading_item(
        "item-audio-1",
        MediaKind::Audiobook,
        Path::new("/audiobooks/earthsea"),
        true,
    );
    let audio_node = make_reading_node(
        "node-audio-1",
        &audio_item.id,
        None,
        CatalogNodeKind::Edition,
        Some(1),
        None,
        true,
        json!({
            "work_id": "ol-work-earthsea-1",
            "edition_id": "ed-audio-inglis",
            "language": "eng",
            "format": "m4b",
            "narrator": "Rob Inglis",
            "abridgement": "unabridged",
            "asin": "B008505123",
            "expected_parts": 10
        }),
    );
    let derived = variant_target_from_catalog_node(&audio_item, &audio_node).unwrap();
    assert_eq!(derived.medium, ReadingMedium::Audiobook);
    assert_eq!(derived.language, "en");
    assert_eq!(derived.narrator.as_deref(), Some("Rob Inglis"));
    assert_eq!(derived.abridgement, Some(AbridgementKind::Unabridged));
    assert_eq!(derived.expected_parts, Some(10));
}

#[cfg(feature = "media-books")]
#[test]
fn author_follow_filtering_enforces_medium_language_date_abridgement_and_narrator_preferences() {
    let now = Utc::now();
    let policy = AuthorFollowPolicy {
        author_id: "author-herbert".to_string(),
        allowed_mediums: BTreeSet::from([ReadingMedium::Audiobook]),
        allowed_languages: BTreeSet::from(["eng".to_string()]),
        not_before: Some(now - chrono::Duration::days(365)),
        allow_future_prerelease: false,
        require_unabridged: true,
        preferred_narrators: BTreeSet::from(["Scott Brick".to_string()]),
        excluded_narrators: BTreeSet::from(["Synthetic TTS".to_string()]),
        excluded_work_ids: BTreeSet::from(["work-excluded".to_string()]),
        excluded_edition_ids: BTreeSet::from(["ed-excluded".to_string()]),
    };

    let make_rel = |id: &str| AuthorWorkRelease {
        release_id: id.to_string(),
        author_id: "author-herbert".to_string(),
        work_id: "work-dune".to_string(),
        edition_id: Some("ed-1".to_string()),
        medium: ReadingMedium::Audiobook,
        format_slot: Some(ReadingFormatSlot::M4b),
        language: Some("en-US".to_string()),
        narrator: Some("Simon Vance".to_string()),
        abridgement: AbridgementKind::Unabridged,
        release_date: Some(now - chrono::Duration::days(10)),
        is_sample: false,
    };

    let rel_ok_other = make_rel("rel-01-other-narrator");
    let mut rel_ok_pref = make_rel("rel-02-preferred-narrator");
    rel_ok_pref.narrator = Some("scott brick".to_string());

    let mut rel_ebook = make_rel("rel-03-ebook");
    rel_ebook.medium = ReadingMedium::Ebook;
    rel_ebook.format_slot = Some(ReadingFormatSlot::Epub);

    let mut rel_fr = make_rel("rel-04-french");
    rel_fr.language = Some("fra".to_string());

    let mut rel_future = make_rel("rel-05-prerelease");
    rel_future.release_date = Some(now + chrono::Duration::days(30));

    let mut rel_abridged = make_rel("rel-06-abridged");
    rel_abridged.abridgement = AbridgementKind::Abridged;

    let mut rel_excluded_narr = make_rel("rel-07-tts");
    rel_excluded_narr.narrator = Some("Synthetic TTS".to_string());

    let mut rel_excluded_work = make_rel("rel-08-excluded-work");
    rel_excluded_work.work_id = "work-excluded".to_string();

    let decision = filter_author_follow_releases(
        &policy,
        &[
            rel_ok_other,
            rel_ok_pref,
            rel_ebook,
            rel_fr,
            rel_future,
            rel_abridged,
            rel_excluded_narr,
            rel_excluded_work,
        ],
        now,
    );

    let accepted_ids: Vec<&str> = decision
        .accepted
        .iter()
        .map(|r| r.release_id.as_str())
        .collect();
    assert_eq!(
        accepted_ids,
        vec!["rel-02-preferred-narrator", "rel-01-other-narrator"],
        "preferred narrator must rank first while filtering out non-compliant releases"
    );
    assert_eq!(decision.rejected.len(), 6);
}

#[cfg(feature = "media-books")]
#[test]
fn metadata_refresh_preserves_user_edition_and_narrator_overrides_and_records_conflicts() {
    let mut node_meta = json!({
        "edition_id": "ed-user-pinned",
        "title": "Old Title",
        "language": "en",
        "narrator": "Rob Inglis",
        "abridgement": "unabridged",
        "format": "m4b",
        "user_overrides": {
            "pinned_edition_id": "ed-user-pinned",
            "pinned_language": "en",
            "pinned_narrator": "Rob Inglis",
            "pinned_abridgement": "unabridged",
            "pinned_format_slot": "m4b"
        }
    });

    let incoming = RefreshedEditionMetadata {
        edition_id: Some("ed-provider-auto-999".to_string()),
        title: Some("A Wizard of Earthsea (Corrected Title)".to_string()),
        language: Some("de".to_string()),
        narrator: Some("Different Narrator".to_string()),
        abridgement: Some(AbridgementKind::Abridged),
        format_slot: Some(ReadingFormatSlot::MultipartMp3),
        isbn13: None,
        asin: Some("B008505123".to_string()),
    };

    let conflicts = apply_metadata_refresh_to_node_meta(&mut node_meta, &incoming).unwrap();
    // User overrides must NEVER be overwritten by upstream metadata refresh.
    assert_eq!(node_meta["edition_id"], "ed-user-pinned");
    assert_eq!(node_meta["language"], "en");
    assert_eq!(node_meta["narrator"], "Rob Inglis");
    assert_eq!(node_meta["abridgement"], "unabridged");
    assert_eq!(node_meta["format"], "m4b");
    // Non-overridden descriptive fields update cleanly.
    assert_eq!(node_meta["title"], "A Wizard of Earthsea (Corrected Title)");
    assert_eq!(node_meta["asin"], "B008505123");

    let conflict_fields: BTreeSet<&str> = conflicts.iter().map(|c| c.field.as_str()).collect();
    assert_eq!(
        conflict_fields,
        BTreeSet::from([
            "edition_id",
            "language",
            "narrator",
            "abridgement",
            "format"
        ])
    );
    assert_eq!(
        node_meta["refresh_override_conflicts"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
}

#[cfg(feature = "media-books")]
#[test]
fn reading_shared_decision_context_enforces_medium_language_narration_and_surface_parity() {
    let now = Utc::now();
    let domain = ReadingDomain::books();
    let audio_item = make_reading_item(
        "item-ctx-audio",
        MediaKind::Audiobook,
        Path::new("/audiobooks"),
        true,
    );
    let audio_node = make_reading_node(
        "node-ctx-audio",
        &audio_item.id,
        None,
        CatalogNodeKind::Edition,
        Some(1),
        Some(1),
        true,
        json!({
            "work_id": "work-earthsea",
            "edition_id": "ed-audio-inglis",
            "language": "en",
            "format": "m4b",
            "narrator": "Rob Inglis",
            "abridgement": "unabridged",
            "expected_parts": 10
        }),
    );

    let available_ebook = ReadingVariantCandidate {
        work_id: "work-earthsea".to_string(),
        edition_id: Some("ed-audio-inglis".to_string()),
        medium: ReadingMedium::Ebook,
        format_slot: Some(ReadingFormatSlot::Epub),
        language: Some("en".to_string()),
        narrator: Some("Rob Inglis".to_string()),
        abridgement: AbridgementKind::Unabridged,
        isbn13: None,
        asin: None,
        part_count: Some(10),
        is_sample: false,
    };
    let matching_audio = ReadingVariantCandidate {
        work_id: "work-earthsea".to_string(),
        edition_id: Some("ed-audio-inglis".to_string()),
        medium: ReadingMedium::Audiobook,
        format_slot: Some(ReadingFormatSlot::M4b),
        language: Some("eng".to_string()),
        narrator: Some("Rob Inglis".to_string()),
        abridgement: AbridgementKind::Unabridged,
        isbn13: None,
        asin: None,
        part_count: Some(10),
        is_sample: false,
    };
    let missing_part_audio = ReadingVariantCandidate {
        part_count: Some(9),
        ..matching_audio.clone()
    };

    // An available ebook MUST NOT satisfy a missing audiobook target; UI, API, and Scheduler agree.
    let available = vec![available_ebook.clone()];
    let eval_surface = |surface: ReadingDecisionSurface, cand: &ReadingVariantCandidate| {
        domain.evaluate_with_context(&ReadingDecisionContext {
            item: &audio_item,
            target_node: &audio_node,
            candidate: cand,
            available_candidates: &available,
            profile: "m4b-default",
            now,
            surface,
        })
    };

    let ui = eval_surface(ReadingDecisionSurface::Ui, &matching_audio);
    let api = eval_surface(ReadingDecisionSurface::Api, &matching_audio);
    let sched = eval_surface(ReadingDecisionSurface::Scheduler, &matching_audio);
    assert!(ui.accepted && ui.cutoff_met && ui.total_score == 1000);
    assert_eq!(ui.accepted, api.accepted);
    assert_eq!(ui.total_score, api.total_score);
    assert_eq!(ui.reasons, api.reasons);
    assert_eq!(ui.accepted, sched.accepted);
    assert_eq!(ui.total_score, sched.total_score);
    assert_eq!(ui.reasons, sched.reasons);

    // Ebook candidate rejected for audiobook target; missing audio part blocks acceptance.
    assert!(!eval_surface(ReadingDecisionSurface::Scheduler, &available_ebook).accepted);
    assert!(!eval_surface(ReadingDecisionSurface::Scheduler, &missing_part_audio).accepted);
}

#[cfg(feature = "media-books")]
#[tokio::test]
async fn readarr_detached_migration_idempotent_double_import_preserves_monitoring_and_separates_homonyms(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("readarr-migrate.sqlite");
    let root = dir.path().join("books");
    fs::create_dir_all(&root)?;

    let batch = vec![
        // Two homonym authors/books with identical author_name and title but distinct detached source IDs.
        DetachedReadingSourceRecord {
            source_system: "readarr".to_string(),
            source_author_id: "author-101".to_string(),
            source_book_id: "book-501".to_string(),
            source_edition_id: "ed-901".to_string(),
            author_name: "John Smith".to_string(),
            title: "The Crossing".to_string(),
            year: Some(1994),
            medium: ReadingMedium::Ebook,
            format_slot: ReadingFormatSlot::Epub,
            language: "eng".to_string(),
            narrator: None,
            abridgement: None,
            expected_parts: None,
            monitored: true,
            root_path: root.clone(),
        },
        DetachedReadingSourceRecord {
            source_system: "readarr".to_string(),
            source_author_id: "author-202".to_string(),
            source_book_id: "book-502".to_string(),
            source_edition_id: "ed-902".to_string(),
            author_name: "John Smith".to_string(),
            title: "The Crossing".to_string(),
            year: Some(2015),
            medium: ReadingMedium::Ebook,
            format_slot: ReadingFormatSlot::Epub,
            language: "eng".to_string(),
            narrator: None,
            abridgement: None,
            expected_parts: None,
            monitored: false,
            root_path: root.clone(),
        },
        DetachedReadingSourceRecord {
            source_system: "readarr".to_string(),
            source_author_id: "author-101".to_string(),
            source_book_id: "book-501".to_string(),
            source_edition_id: "ed-audio-901".to_string(),
            author_name: "John Smith".to_string(),
            title: "The Crossing".to_string(),
            year: Some(1994),
            medium: ReadingMedium::Audiobook,
            format_slot: ReadingFormatSlot::MultipartMp3,
            language: "en".to_string(),
            narrator: Some("Narrator One".to_string()),
            abridgement: Some(AbridgementKind::Unabridged),
            expected_parts: Some(3),
            monitored: true,
            root_path: root.clone(),
        },
    ];

    {
        let db = Database::open(&db_path)?;
        let first = reconcile_detached_reading_import(&db, &batch).await?;
        assert_eq!(first.inserted_items, 3);
        assert_eq!(first.updated_items, 0);
        assert_eq!(first.upserted_editions, 3);

        // Second import must be strictly idempotent without merging homonyms or changing monitoring.
        let second = reconcile_detached_reading_import(&db, &batch).await?;
        assert_eq!(second.inserted_items, 0);
        assert_eq!(second.updated_items, 3);
        assert_eq!(second.item_ids, first.item_ids);
    }

    // Reopen DB and verify homonyms stayed separate and detached source IDs + monitoring survived.
    {
        let db = Database::open(&db_path)?;
        let books = db.list_catalog_items(Some(MediaKind::Book)).await?;
        assert_eq!(books.len(), 2, "homonym books must never be merged");
        let b1 = books
            .iter()
            .find(|b| b.metadata_json["source_book_id"] == "book-501")
            .expect("book-501 present");
        let b2 = books
            .iter()
            .find(|b| b.metadata_json["source_book_id"] == "book-502")
            .expect("book-502 present");
        assert!(b1.monitored);
        assert!(!b2.monitored);
        assert_eq!(b1.metadata_json["source_author_id"], "author-101");
        assert_eq!(b2.metadata_json["source_author_id"], "author-202");

        let audiobooks = db.list_catalog_items(Some(MediaKind::Audiobook)).await?;
        assert_eq!(audiobooks.len(), 1);
        let audio_nodes = db.list_catalog_nodes(&audiobooks[0].id).await?;
        assert_eq!(
            audio_nodes
                .iter()
                .filter(|n| n.node_kind == CatalogNodeKind::Chapter)
                .count(),
            3
        );
    }

    Ok(())
}

#[cfg(feature = "media-books")]
#[tokio::test]
async fn reading_shadow_scan_stable_cursor_under_deletes_inserts_and_two_restarts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("reading-stable-cursor.sqlite");
    let root = dir.path().join("books");
    fs::create_dir_all(&root)?;

    {
        let db = Database::open(&db_path)?;
        for (id, kind) in [
            ("item-01", MediaKind::Book),
            ("item-02", MediaKind::Audiobook),
            ("item-03", MediaKind::Book),
            ("item-04", MediaKind::Audiobook),
        ] {
            let item = make_reading_item(id, kind, &root, true);
            db.upsert_catalog_item(&item).await?;
            let node_kind = if kind == MediaKind::Book {
                CatalogNodeKind::Edition
            } else {
                CatalogNodeKind::Chapter
            };
            db.upsert_catalog_node(&make_reading_node(
                &format!("node-{id}"),
                id,
                None,
                node_kind,
                Some(1),
                Some(1),
                true,
                json!({ "edition_id": "ed-1", "language": "en" }),
            ))
            .await?;
        }

        let cancel = CancellationToken::new();
        let mod1 = ReadingCatalogModule::books(db.clone()).with_page_size(2);
        let p1 = mod1.scan_next_page(&cancel).await?;
        assert_eq!(p1.scanned_item_ids, vec!["item-01", "item-02"]);
        assert!(!p1.cycle_completed);

        // Delete upper bound `item-04` and insert new `item-05` mid-cycle.
        db.delete_catalog_item("item-04").await?;
        let added = make_reading_item("item-05", MediaKind::Book, &root, true);
        db.upsert_catalog_item(&added).await?;
        db.upsert_catalog_node(&make_reading_node(
            "node-item-05",
            "item-05",
            None,
            CatalogNodeKind::Edition,
            Some(1),
            Some(1),
            true,
            json!({ "edition_id": "ed-1", "language": "en" }),
        ))
        .await?;
    }

    // Restart 1: completes remaining in-bound item `item-03` cleanly.
    {
        let db = Database::open(&db_path)?;
        let cancel = CancellationToken::new();
        let mod2 = ReadingCatalogModule::books(db).with_page_size(2);
        let p2 = mod2.scan_next_page(&cancel).await?;
        assert_eq!(p2.scanned_item_ids, vec!["item-03"]);
        assert!(p2.cycle_completed);
        assert_eq!(mod2.cursor().await?, ReadingScanCursor::default());
    }

    // Restart 2: picks up newly inserted `item-05` in the fresh cycle.
    {
        let db = Database::open(&db_path)?;
        let cancel = CancellationToken::new();
        let mod3 = ReadingCatalogModule::books(db).with_page_size(2);
        let p3 = mod3.scan_next_page(&cancel).await?;
        assert_eq!(p3.scanned_item_ids, vec!["item-01", "item-02"]);
        let p4 = mod3.scan_next_page(&cancel).await?;
        assert_eq!(p4.scanned_item_ids, vec!["item-03", "item-05"]);
        assert!(p4.cycle_completed);
    }

    Ok(())
}
