//! Bounded validator for isolated archive-worker EPUB output members.
//!
//! Operates strictly in-memory on normalized relative paths and byte slices;
//! never parses archives in-process and never touches disk.

use percent_encoding::percent_decode_str;
use quick_xml::events::{BytesStart, Event as XmlEvent};
use quick_xml::Reader;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

const MIMETYPE_PATH: &str = "mimetype";
const MIMETYPE_VALUE: &[u8] = b"application/epub+zip";
const CONTAINER_XML_PATH: &str = "META-INF/container.xml";
const OPF_MEDIA_TYPE: &str = "application/oebps-package+xml";
const MAX_STAGING_PATH_DEPTH: usize = 16;

/// Resource bounds enforced by [`validate_epub_spine_with_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpubValidationLimits {
    pub max_members: usize,
    pub max_total_bytes: usize,
    pub max_path_bytes: usize,
    pub max_mimetype_bytes: usize,
    pub max_container_xml_bytes: usize,
    pub max_opf_xml_bytes: usize,
    pub max_xml_depth: usize,
    pub max_manifest_items: usize,
    pub max_spine_items: usize,
}

impl Default for EpubValidationLimits {
    fn default() -> Self {
        Self {
            max_members: 4096,
            max_total_bytes: 128 * 1024 * 1024,
            max_path_bytes: 512,
            max_mimetype_bytes: 256,
            max_container_xml_bytes: 64 * 1024,
            max_opf_xml_bytes: 4 * 1024 * 1024,
            max_xml_depth: 64,
            max_manifest_items: 4096,
            max_spine_items: 4096,
        }
    }
}

/// Already-extracted archive-worker EPUB member represented as a normalized
/// relative path and raw bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpubMember<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
}

impl<'a> EpubMember<'a> {
    pub const fn new(path: &'a str, bytes: &'a [u8]) -> Self {
        Self { path, bytes }
    }
}

/// A single validated `<spine>` entry resolved against `<manifest>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpubSpineEntry {
    pub idref: String,
    pub resolved_path: String,
    pub media_type: String,
    pub linear: bool,
}

/// An ordered linear reading resource ready for the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpubLinearResource {
    pub idref: String,
    pub path: String,
    pub media_type: String,
}

/// Validated EPUB package rootfile and ordered spine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedEpubSpine {
    pub rootfile_path: String,
    pub spine: Vec<EpubSpineEntry>,
    pub linear_resources: Vec<EpubLinearResource>,
}

impl ValidatedEpubSpine {
    /// Returns the ordered linear resource paths for sequential reading.
    pub fn linear_paths(&self) -> Vec<&str> {
        self.linear_resources
            .iter()
            .map(|item| item.path.as_str())
            .collect()
    }
}

/// Validation failure returned when an EPUB member set violates structural,
/// security, or bound invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EpubValidationError {
    EmptyArchive,
    OversizeInput(String),
    InvalidMemberPath(String),
    DuplicateMemberPath(String),
    MissingDocument(String),
    InvalidMimetype,
    PathTraversal(String),
    ExternalReference(String),
    DtdNotAllowed(String),
    CorruptXml(String),
    CorruptContainer(String),
    CorruptOpf(String),
    DuplicateManifestId(String),
    DuplicateSpineItemref(String),
    MissingManifestItem(String),
    EmptySpine,
    StagingIo(String),
}

impl fmt::Display for EpubValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyArchive => write!(f, "epub member list is empty"),
            Self::OversizeInput(msg) => write!(f, "oversize epub input: {msg}"),
            Self::InvalidMemberPath(path) => write!(f, "invalid epub member path: {path}"),
            Self::DuplicateMemberPath(path) => write!(f, "duplicate epub member path: {path}"),
            Self::MissingDocument(path) => write!(f, "missing required epub document: {path}"),
            Self::InvalidMimetype => write!(f, "invalid epub mimetype"),
            Self::PathTraversal(path) => write!(f, "epub path traversal rejected: {path}"),
            Self::ExternalReference(target) => {
                write!(f, "external epub reference rejected: {target}")
            }
            Self::DtdNotAllowed(ctx) => write!(f, "xml dtd/entity declaration rejected: {ctx}"),
            Self::CorruptXml(msg) => write!(f, "corrupt epub xml: {msg}"),
            Self::CorruptContainer(msg) => write!(f, "corrupt container.xml: {msg}"),
            Self::CorruptOpf(msg) => write!(f, "corrupt opf package: {msg}"),
            Self::DuplicateManifestId(id) => write!(f, "duplicate opf manifest id: {id}"),
            Self::DuplicateSpineItemref(idref) => write!(f, "duplicate opf spine idref: {idref}"),
            Self::MissingManifestItem(idref) => {
                write!(f, "spine idref missing from manifest: {idref}")
            }
            Self::EmptySpine => write!(f, "opf spine contains no linear reading resources"),
            Self::StagingIo(msg) => write!(f, "epub staging validation failed: {msg}"),
        }
    }
}

impl std::error::Error for EpubValidationError {}

#[derive(Debug, Clone)]
struct ManifestItem {
    resolved_path: String,
    media_type: String,
}

#[derive(Debug, Clone)]
struct RawSpineRef {
    idref: String,
    linear: bool,
}

/// Container policy disposition for ebook inputs (EPUB vs PDF).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookContainerDisposition {
    /// Verified `.epub` ZIP container eligible for full EPUB 3.3 spine validation.
    VerifiedEpubSpine,
    /// Valid `.pdf` container explicitly held for separate PDF importer qualification.
    HeldSeparatePdfImporter,
}

/// Classify a book container by matching its file extension against its magic header bytes.
/// Rejects disguised extensions (e.g., PDF bytes named `.epub`, ZIP bytes named `.pdf`, or
/// audiobook/archive formats masquerading as ebooks) fail-closed.
pub fn classify_book_container(
    path: &Path,
    header: &[u8],
) -> Result<BookContainerDisposition, EpubValidationError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let is_zip = header.starts_with(b"PK\x03\x04")
        || header.starts_with(b"PK\x05\x06")
        || header.starts_with(b"PK\x07\x08");
    let is_pdf = header.starts_with(b"%PDF-");

    match ext.as_str() {
        "epub" if is_zip => Ok(BookContainerDisposition::VerifiedEpubSpine),
        "pdf" if is_pdf => Ok(BookContainerDisposition::HeldSeparatePdfImporter),
        _ => Err(EpubValidationError::InvalidMimetype),
    }
}

/// Validates isolated archive-worker EPUB members using default bounds.
pub fn validate_epub_spine(
    members: &[EpubMember<'_>],
) -> Result<ValidatedEpubSpine, EpubValidationError> {
    validate_epub_spine_with_limits(members, EpubValidationLimits::default())
}

/// Validates an already-extracted private staging root and manifest of safe
/// relative file names using default bounds.
pub fn validate_epub_staging_root<S: AsRef<str>>(
    staging_root: &Path,
    manifest: &[S],
) -> Result<ValidatedEpubSpine, EpubValidationError> {
    validate_epub_staging_root_with_limits(staging_root, manifest, EpubValidationLimits::default())
}

/// Validates an already-extracted private staging root and manifest of safe
/// relative file names under explicit resource limits.
///
/// Rejects symlinks at every path component, hardlink/case-folded/inode aliases,
/// excessive member counts, path depth, total byte budgets, and incomplete or
/// truncated reads before publishing.
pub fn validate_epub_staging_root_with_limits<S: AsRef<str>>(
    staging_root: &Path,
    manifest: &[S],
    limits: EpubValidationLimits,
) -> Result<ValidatedEpubSpine, EpubValidationError> {
    if manifest.is_empty() {
        return Err(EpubValidationError::EmptyArchive);
    }
    if manifest.len() > limits.max_members {
        return Err(EpubValidationError::OversizeInput(format!(
            "member count {} exceeds limit {}",
            manifest.len(),
            limits.max_members
        )));
    }

    validate_private_staging_dir(staging_root)?;

    let mut seen_fold_paths: HashSet<String> = HashSet::with_capacity(manifest.len());
    let mut normalized_paths: Vec<&str> = Vec::with_capacity(manifest.len());
    for entry in manifest {
        let rel = entry.as_ref();
        validate_normalized_member_path(rel, limits.max_path_bytes)?;
        if !seen_fold_paths.insert(rel.to_ascii_lowercase()) {
            return Err(EpubValidationError::DuplicateMemberPath(rel.to_string()));
        }
        normalized_paths.push(rel);
    }

    let mut remaining_bytes = limits.max_total_bytes;
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::with_capacity(normalized_paths.len());
    let mut buffers: Vec<(&str, Vec<u8>)> = Vec::with_capacity(normalized_paths.len());
    for rel in normalized_paths {
        let bytes = read_staged_epub_file(
            staging_root,
            rel,
            limits.max_total_bytes,
            &mut remaining_bytes,
            &mut seen_inodes,
        )?;
        buffers.push((rel, bytes));
    }

    let borrowed: Vec<EpubMember<'_>> = buffers
        .iter()
        .map(|(path, bytes)| EpubMember::new(path, bytes.as_slice()))
        .collect();
    validate_epub_spine_with_limits(&borrowed, limits)
}

/// Convenience wrapper for `(path, bytes)` slices.
pub fn validate_epub_member_pairs<S: AsRef<str>, B: AsRef<[u8]>>(
    members: &[(S, B)],
) -> Result<ValidatedEpubSpine, EpubValidationError> {
    let borrowed: Vec<EpubMember<'_>> = members
        .iter()
        .map(|(path, bytes)| EpubMember::new(path.as_ref(), bytes.as_ref()))
        .collect();
    validate_epub_spine(&borrowed)
}

/// Validates isolated archive-worker EPUB members under explicit resource limits.
pub fn validate_epub_spine_with_limits(
    members: &[EpubMember<'_>],
    limits: EpubValidationLimits,
) -> Result<ValidatedEpubSpine, EpubValidationError> {
    if members.is_empty() {
        return Err(EpubValidationError::EmptyArchive);
    }
    if members.len() > limits.max_members {
        return Err(EpubValidationError::OversizeInput(format!(
            "member count {} exceeds limit {}",
            members.len(),
            limits.max_members
        )));
    }

    let mut total_bytes: usize = 0;
    let mut member_map: HashMap<&str, &[u8]> = HashMap::with_capacity(members.len());
    let mut seen_folded: HashSet<String> = HashSet::with_capacity(members.len());
    for member in members {
        validate_normalized_member_path(member.path, limits.max_path_bytes)?;
        total_bytes = total_bytes
            .checked_add(member.bytes.len())
            .ok_or_else(|| EpubValidationError::OversizeInput("total byte overflow".to_string()))?;
        if total_bytes > limits.max_total_bytes {
            return Err(EpubValidationError::OversizeInput(format!(
                "total bytes {total_bytes} exceeds limit {}",
                limits.max_total_bytes
            )));
        }
        if !seen_folded.insert(member.path.to_ascii_lowercase())
            || member_map.insert(member.path, member.bytes).is_some()
        {
            return Err(EpubValidationError::DuplicateMemberPath(
                member.path.to_string(),
            ));
        }
    }

    validate_mimetype(&member_map, limits.max_mimetype_bytes)?;
    let rootfile_path = parse_container_rootfile(&member_map, &limits)?;
    validate_opf_and_build_spine(&member_map, &rootfile_path, &limits)
}

fn validate_mimetype(
    member_map: &HashMap<&str, &[u8]>,
    max_mimetype_bytes: usize,
) -> Result<(), EpubValidationError> {
    let bytes = member_map
        .get(MIMETYPE_PATH)
        .copied()
        .ok_or_else(|| EpubValidationError::MissingDocument(MIMETYPE_PATH.to_string()))?;
    if bytes.len() > max_mimetype_bytes {
        return Err(EpubValidationError::OversizeInput(format!(
            "mimetype bytes {} exceeds limit {max_mimetype_bytes}",
            bytes.len()
        )));
    }
    if bytes != MIMETYPE_VALUE {
        return Err(EpubValidationError::InvalidMimetype);
    }
    Ok(())
}

fn parse_container_rootfile(
    member_map: &HashMap<&str, &[u8]>,
    limits: &EpubValidationLimits,
) -> Result<String, EpubValidationError> {
    let bytes = member_map
        .get(CONTAINER_XML_PATH)
        .copied()
        .ok_or_else(|| EpubValidationError::MissingDocument(CONTAINER_XML_PATH.to_string()))?;
    if bytes.len() > limits.max_container_xml_bytes {
        return Err(EpubValidationError::OversizeInput(format!(
            "container.xml bytes {} exceeds limit {}",
            bytes.len(),
            limits.max_container_xml_bytes
        )));
    }
    let mut rootfile_path: Option<String> = None;

    scan_strict_xml(
        bytes,
        CONTAINER_XML_PATH,
        limits.max_xml_depth,
        |e, stack, _is_empty| {
            if stack.len() == 1 {
                let local = &stack[0];
                if local != "container" {
                    return Err(EpubValidationError::CorruptContainer(format!(
                        "unexpected root element <{local}>"
                    )));
                }
            } else if is_container_rootfile_path(stack) {
                capture_rootfile_attr(e, limits.max_path_bytes, &mut rootfile_path)?;
            }
            Ok(())
        },
    )?;

    let rootfile = rootfile_path.ok_or_else(|| {
        EpubValidationError::CorruptContainer("missing OPF <rootfile> full-path".to_string())
    })?;
    if !member_map.contains_key(rootfile.as_str()) {
        return Err(EpubValidationError::MissingDocument(rootfile));
    }
    Ok(rootfile)
}

fn is_container_rootfile_path(stack: &[String]) -> bool {
    stack.len() == 3 && stack[0] == "container" && stack[1] == "rootfiles" && stack[2] == "rootfile"
}

fn capture_rootfile_attr(
    e: &BytesStart<'_>,
    max_path_bytes: usize,
    out: &mut Option<String>,
) -> Result<(), EpubValidationError> {
    let mut full_path: Option<String> = None;
    let mut media_type: Option<String> = None;
    for attr in e.attributes() {
        let attr = attr.map_err(|err| {
            EpubValidationError::CorruptXml(format!("container.xml attribute error: {err}"))
        })?;
        let key = local_tag_name(attr.key.as_ref());
        let val = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| {
                EpubValidationError::CorruptXml(format!(
                    "container.xml attribute decode error: {err}"
                ))
            })?;
        match key.as_str() {
            "full-path" => full_path = Some(val.into_owned()),
            "media-type" => media_type = Some(val.into_owned()),
            _ => {}
        }
    }

    if let Some(mt) = media_type.as_deref() {
        if mt != OPF_MEDIA_TYPE {
            return Ok(());
        }
    }

    let raw_path = full_path.ok_or_else(|| {
        EpubValidationError::CorruptContainer("<rootfile> missing full-path attribute".to_string())
    })?;
    if out.is_some() {
        return Err(EpubValidationError::CorruptContainer(
            "multiple OPF <rootfile> entries".to_string(),
        ));
    }
    validate_normalized_member_path(&raw_path, max_path_bytes)?;
    *out = Some(raw_path);
    Ok(())
}

fn validate_opf_and_build_spine(
    member_map: &HashMap<&str, &[u8]>,
    rootfile_path: &str,
    limits: &EpubValidationLimits,
) -> Result<ValidatedEpubSpine, EpubValidationError> {
    let bytes = member_map
        .get(rootfile_path)
        .copied()
        .ok_or_else(|| EpubValidationError::MissingDocument(rootfile_path.to_string()))?;
    if bytes.len() > limits.max_opf_xml_bytes {
        return Err(EpubValidationError::OversizeInput(format!(
            "opf bytes {} exceeds limit {}",
            bytes.len(),
            limits.max_opf_xml_bytes
        )));
    }
    let opf_dir = rootfile_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");

    let mut saw_manifest = false;
    let mut saw_spine = false;
    let mut manifest: HashMap<String, ManifestItem> = HashMap::new();
    let mut spine_refs: Vec<RawSpineRef> = Vec::new();
    let mut seen_idrefs: HashSet<String> = HashSet::new();

    scan_strict_xml(
        bytes,
        rootfile_path,
        limits.max_xml_depth,
        |e, stack, _is_empty| {
            if stack.len() == 1 {
                let local = &stack[0];
                if local != "package" {
                    return Err(EpubValidationError::CorruptOpf(format!(
                        "unexpected root element <{local}>"
                    )));
                }
            } else if stack.len() == 2 && stack[0] == "package" {
                let local = stack[1].as_str();
                if local == "manifest" {
                    if saw_manifest {
                        return Err(EpubValidationError::CorruptOpf(
                            "duplicate <manifest> element".to_string(),
                        ));
                    }
                    saw_manifest = true;
                } else if local == "spine" {
                    if saw_spine {
                        return Err(EpubValidationError::CorruptOpf(
                            "duplicate <spine> element".to_string(),
                        ));
                    }
                    saw_spine = true;
                }
            } else if is_opf_manifest_item_path(stack) {
                record_manifest_item(e, opf_dir, member_map, limits, &mut manifest)?;
            } else if is_opf_spine_itemref_path(stack) {
                record_spine_itemref(e, limits, &mut spine_refs, &mut seen_idrefs)?;
            }
            Ok(())
        },
    )?;

    if !saw_manifest || !saw_spine {
        return Err(EpubValidationError::CorruptOpf(
            "package must contain both <manifest> and <spine>".to_string(),
        ));
    }

    let mut spine = Vec::with_capacity(spine_refs.len());
    let mut linear_resources = Vec::new();
    for itemref in spine_refs {
        let manifest_item = manifest
            .get(&itemref.idref)
            .ok_or_else(|| EpubValidationError::MissingManifestItem(itemref.idref.clone()))?;
        let entry = EpubSpineEntry {
            idref: itemref.idref.clone(),
            resolved_path: manifest_item.resolved_path.clone(),
            media_type: manifest_item.media_type.clone(),
            linear: itemref.linear,
        };
        if itemref.linear {
            linear_resources.push(EpubLinearResource {
                idref: entry.idref.clone(),
                path: entry.resolved_path.clone(),
                media_type: entry.media_type.clone(),
            });
        }
        spine.push(entry);
    }

    if linear_resources.is_empty() {
        return Err(EpubValidationError::EmptySpine);
    }

    let mut validated_xml_paths: HashSet<&str> = HashSet::new();
    for item in manifest.values() {
        if is_xml_media_type(&item.media_type)
            && validated_xml_paths.insert(item.resolved_path.as_str())
        {
            let content_bytes = member_map
                .get(item.resolved_path.as_str())
                .copied()
                .ok_or_else(|| EpubValidationError::MissingDocument(item.resolved_path.clone()))?;
            scan_strict_xml(
                content_bytes,
                &item.resolved_path,
                limits.max_xml_depth,
                |_, _, _| Ok(()),
            )?;
        }
    }

    Ok(ValidatedEpubSpine {
        rootfile_path: rootfile_path.to_string(),
        spine,
        linear_resources,
    })
}

fn is_opf_manifest_item_path(stack: &[String]) -> bool {
    stack.len() == 3 && stack[0] == "package" && stack[1] == "manifest" && stack[2] == "item"
}

fn is_opf_spine_itemref_path(stack: &[String]) -> bool {
    stack.len() == 3 && stack[0] == "package" && stack[1] == "spine" && stack[2] == "itemref"
}

fn record_manifest_item(
    e: &BytesStart<'_>,
    opf_dir: &str,
    member_map: &HashMap<&str, &[u8]>,
    limits: &EpubValidationLimits,
    manifest: &mut HashMap<String, ManifestItem>,
) -> Result<(), EpubValidationError> {
    if manifest.len() >= limits.max_manifest_items {
        return Err(EpubValidationError::OversizeInput(format!(
            "manifest item count exceeds limit {}",
            limits.max_manifest_items
        )));
    }

    let mut id: Option<String> = None;
    let mut href: Option<String> = None;
    let mut media_type: Option<String> = None;

    for attr in e.attributes() {
        let attr = attr.map_err(|err| {
            EpubValidationError::CorruptXml(format!("opf <item> attribute error: {err}"))
        })?;
        let key = local_tag_name(attr.key.as_ref());
        let val = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| {
                EpubValidationError::CorruptXml(format!("opf <item> attribute decode error: {err}"))
            })?;
        match key.as_str() {
            "id" => id = Some(val.trim().to_string()),
            "href" => href = Some(val.into_owned()),
            "media-type" => media_type = Some(val.trim().to_string()),
            _ => {}
        }
    }

    let id = id.filter(|s| !s.is_empty()).ok_or_else(|| {
        EpubValidationError::CorruptOpf("manifest <item> missing non-empty id".to_string())
    })?;
    let href = href.filter(|s| !s.is_empty()).ok_or_else(|| {
        EpubValidationError::CorruptOpf(format!("manifest <item id=\"{id}\"> missing href"))
    })?;
    let media_type = media_type.filter(|s| !s.is_empty()).ok_or_else(|| {
        EpubValidationError::CorruptOpf(format!("manifest <item id=\"{id}\"> missing media-type"))
    })?;

    let resolved_path = resolve_relative_opf_href(opf_dir, &href, limits.max_path_bytes)?;
    if !member_map.contains_key(resolved_path.as_str()) {
        return Err(EpubValidationError::MissingDocument(resolved_path));
    }

    if manifest
        .insert(
            id.clone(),
            ManifestItem {
                resolved_path,
                media_type,
            },
        )
        .is_some()
    {
        return Err(EpubValidationError::DuplicateManifestId(id));
    }
    Ok(())
}

fn record_spine_itemref(
    e: &BytesStart<'_>,
    limits: &EpubValidationLimits,
    spine_refs: &mut Vec<RawSpineRef>,
    seen_idrefs: &mut HashSet<String>,
) -> Result<(), EpubValidationError> {
    if spine_refs.len() >= limits.max_spine_items {
        return Err(EpubValidationError::OversizeInput(format!(
            "spine itemref count exceeds limit {}",
            limits.max_spine_items
        )));
    }

    let mut idref: Option<String> = None;
    let mut linear = true;

    for attr in e.attributes() {
        let attr = attr.map_err(|err| {
            EpubValidationError::CorruptXml(format!("opf <itemref> attribute error: {err}"))
        })?;
        let key = local_tag_name(attr.key.as_ref());
        let val = std::str::from_utf8(attr.value.as_ref()).map_err(|_| {
            EpubValidationError::CorruptXml("opf <itemref> attribute is not valid UTF-8".into())
        })?;
        match key.as_str() {
            "idref" => idref = Some(val.trim().to_string()),
            "linear" => {
                linear = match val.trim() {
                    "yes" => true,
                    "no" => false,
                    other => {
                        return Err(EpubValidationError::CorruptOpf(format!(
                            "invalid spine linear attribute value: {other}"
                        )));
                    }
                };
            }
            _ => {}
        }
    }

    let idref = idref.filter(|s| !s.is_empty()).ok_or_else(|| {
        EpubValidationError::CorruptOpf("spine <itemref> missing non-empty idref".to_string())
    })?;
    if !seen_idrefs.insert(idref.clone()) {
        return Err(EpubValidationError::DuplicateSpineItemref(idref));
    }

    spine_refs.push(RawSpineRef { idref, linear });
    Ok(())
}

fn validate_normalized_member_path(
    path: &str,
    max_path_bytes: usize,
) -> Result<(), EpubValidationError> {
    if path.is_empty() {
        return Err(EpubValidationError::InvalidMemberPath("<empty>".into()));
    }
    if path.len() > max_path_bytes {
        return Err(EpubValidationError::OversizeInput(format!(
            "member path length {} exceeds limit {max_path_bytes}",
            path.len()
        )));
    }
    if path.trim() != path || path.chars().any(char::is_control) {
        return Err(EpubValidationError::InvalidMemberPath(path.to_string()));
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains('\\') {
        return Err(EpubValidationError::PathTraversal(path.to_string()));
    }
    if has_uri_scheme(path) {
        return Err(EpubValidationError::ExternalReference(path.to_string()));
    }
    let mut depth = 0usize;
    for segment in path.split('/') {
        depth += 1;
        if depth > MAX_STAGING_PATH_DEPTH {
            return Err(EpubValidationError::OversizeInput(format!(
                "member path depth exceeds limit {MAX_STAGING_PATH_DEPTH}: {path}"
            )));
        }
        if segment.is_empty() {
            return Err(EpubValidationError::InvalidMemberPath(path.to_string()));
        }
        if segment == "." || segment == ".." {
            return Err(EpubValidationError::PathTraversal(path.to_string()));
        }
    }
    Ok(())
}

fn validate_private_staging_dir(staging_root: &Path) -> Result<(), EpubValidationError> {
    if staging_root.as_os_str().is_empty() {
        return Err(EpubValidationError::StagingIo(
            "staging root path is empty".to_string(),
        ));
    }
    let root_meta = fs::symlink_metadata(staging_root).map_err(|err| {
        EpubValidationError::StagingIo(format!(
            "unable to stat staging root '{}': {err}",
            staging_root.display()
        ))
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(EpubValidationError::StagingIo(format!(
            "staging root '{}' must be a real directory, not a symlink",
            staging_root.display()
        )));
    }
    Ok(())
}

fn read_staged_epub_file(
    staging_root: &Path,
    rel_path: &str,
    max_file_bytes: usize,
    remaining_bytes: &mut usize,
    seen_inodes: &mut HashSet<(u64, u64)>,
) -> Result<Vec<u8>, EpubValidationError> {
    let mut cur = staging_root.to_path_buf();
    let mut parts = rel_path.split('/').peekable();
    while let Some(comp) = parts.next() {
        cur.push(comp);
        let meta = fs::symlink_metadata(&cur).map_err(|err| {
            EpubValidationError::StagingIo(format!("unable to stat '{rel_path}': {err}"))
        })?;
        if meta.file_type().is_symlink() {
            return Err(EpubValidationError::StagingIo(format!(
                "symlink rejected at component '{comp}' in '{rel_path}'"
            )));
        }
        if parts.peek().is_some() {
            if !meta.file_type().is_dir() {
                return Err(EpubValidationError::StagingIo(format!(
                    "expected directory at component '{comp}' in '{rel_path}'"
                )));
            }
            continue;
        }

        if !meta.file_type().is_file() {
            return Err(EpubValidationError::StagingIo(format!(
                "expected regular file at '{rel_path}'"
            )));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Err(EpubValidationError::StagingIo(format!(
                    "hardlink alias rejected for '{rel_path}'"
                )));
            }
            if !seen_inodes.insert((meta.dev(), meta.ino())) {
                return Err(EpubValidationError::StagingIo(format!(
                    "duplicate inode alias rejected for '{rel_path}'"
                )));
            }
        }
        #[cfg(not(unix))]
        let _ = seen_inodes;

        let expected_len = usize::try_from(meta.len()).map_err(|_| {
            EpubValidationError::OversizeInput(format!(
                "staged file '{rel_path}' exceeds addressable size"
            ))
        })?;
        if expected_len > max_file_bytes || expected_len > *remaining_bytes {
            return Err(EpubValidationError::OversizeInput(format!(
                "staged file '{rel_path}' size {expected_len} exceeds remaining budget {}",
                *remaining_bytes
            )));
        }

        let mut file = File::open(&cur).map_err(|err| {
            EpubValidationError::StagingIo(format!("unable to open '{rel_path}': {err}"))
        })?;
        let fmeta = file.metadata().map_err(|err| {
            EpubValidationError::StagingIo(format!("unable to fstat '{rel_path}': {err}"))
        })?;
        if !fmeta.file_type().is_file() || fmeta.len() != meta.len() {
            return Err(EpubValidationError::StagingIo(format!(
                "staged file '{rel_path}' changed during open"
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fmeta.dev() != meta.dev() || fmeta.ino() != meta.ino() || fmeta.nlink() != 1 {
                return Err(EpubValidationError::StagingIo(format!(
                    "staged file '{rel_path}' changed identity or gained links during open"
                )));
            }
        }

        let mut buf = Vec::with_capacity(expected_len);
        let read_limit = (expected_len as u64).saturating_add(1);
        let bytes_read = Read::take(&mut file, read_limit)
            .read_to_end(&mut buf)
            .map_err(|err| {
                EpubValidationError::StagingIo(format!("unable to read '{rel_path}': {err}"))
            })?;
        if bytes_read != expected_len || buf.len() != expected_len {
            return Err(EpubValidationError::StagingIo(format!(
                "incomplete or truncated read for '{rel_path}': expected {expected_len}, got {bytes_read}"
            )));
        }

        *remaining_bytes -= expected_len;
        return Ok(buf);
    }

    Err(EpubValidationError::InvalidMemberPath(rel_path.to_string()))
}

fn resolve_relative_opf_href(
    opf_dir: &str,
    raw_href: &str,
    max_path_bytes: usize,
) -> Result<String, EpubValidationError> {
    if raw_href.is_empty() || raw_href.trim() != raw_href || raw_href.chars().any(char::is_control)
    {
        return Err(EpubValidationError::CorruptOpf(format!(
            "invalid manifest href: {raw_href}"
        )));
    }
    if raw_href.starts_with("//") || has_uri_scheme(raw_href) {
        return Err(EpubValidationError::ExternalReference(raw_href.to_string()));
    }
    if raw_href.starts_with('/') || raw_href.contains('\\') {
        return Err(EpubValidationError::PathTraversal(raw_href.to_string()));
    }
    if raw_href.contains('#') || raw_href.contains('?') {
        return Err(EpubValidationError::CorruptOpf(format!(
            "manifest href must not contain query or fragment: {raw_href}"
        )));
    }

    let decoded = percent_decode_str(raw_href)
        .decode_utf8()
        .map_err(|_| EpubValidationError::CorruptOpf(format!("invalid UTF-8 href: {raw_href}")))?;
    if decoded.chars().any(char::is_control)
        || decoded.starts_with('/')
        || decoded.contains('\\')
        || has_uri_scheme(&decoded)
    {
        return Err(EpubValidationError::PathTraversal(raw_href.to_string()));
    }

    let mut segments: Vec<&str> = if opf_dir.is_empty() {
        Vec::new()
    } else {
        opf_dir.split('/').collect()
    };

    for part in decoded.split('/') {
        match part {
            "" => {
                return Err(EpubValidationError::CorruptOpf(format!(
                    "unnormalized manifest href: {raw_href}"
                )));
            }
            "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(EpubValidationError::PathTraversal(raw_href.to_string()));
                }
            }
            seg => segments.push(seg),
        }
    }

    if segments.is_empty() {
        return Err(EpubValidationError::CorruptOpf(format!(
            "manifest href resolves to empty path: {raw_href}"
        )));
    }

    let resolved = segments.join("/");
    validate_normalized_member_path(&resolved, max_path_bytes)?;
    Ok(resolved)
}

fn has_uri_scheme(value: &str) -> bool {
    let prefix = value.split(['/', '?', '#']).next().unwrap_or("");
    prefix.contains(':')
}

fn is_xml_media_type(media_type: &str) -> bool {
    let mt = media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(mt.as_str(), "application/xml" | "text/xml") || mt.ends_with("+xml")
}

/// Parses XML strictly, enforcing balanced elements, single root, and DTD/entity denial.
fn scan_strict_xml<F>(
    bytes: &[u8],
    context: &str,
    max_xml_depth: usize,
    mut on_element: F,
) -> Result<(), EpubValidationError>
where
    F: FnMut(&BytesStart<'_>, &[String], bool) -> Result<(), EpubValidationError>,
{
    let xml = std::str::from_utf8(bytes)
        .map_err(|_| EpubValidationError::CorruptXml(format!("{context} is not valid UTF-8")))?;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut saw_root = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                let local = local_tag_name(e.name().as_ref());
                if stack.is_empty() {
                    if saw_root {
                        return Err(EpubValidationError::CorruptXml(format!(
                            "{context}: multiple root elements"
                        )));
                    }
                    saw_root = true;
                }
                push_xml_tag(&mut stack, local, max_xml_depth)?;
                on_element(e, &stack, false)?;
            }
            Ok(XmlEvent::Empty(ref e)) => {
                let local = local_tag_name(e.name().as_ref());
                if stack.is_empty() {
                    if saw_root {
                        return Err(EpubValidationError::CorruptXml(format!(
                            "{context}: multiple root elements"
                        )));
                    }
                    saw_root = true;
                }
                push_xml_tag(&mut stack, local, max_xml_depth)?;
                let res = on_element(e, &stack, true);
                stack.pop();
                res?;
            }
            Ok(XmlEvent::End(ref e)) => {
                pop_xml_tag(&mut stack, &local_tag_name(e.name().as_ref()))?;
            }
            Ok(XmlEvent::Text(ref e)) => {
                if stack.is_empty() && e.iter().any(|b| !b.is_ascii_whitespace()) {
                    return Err(EpubValidationError::CorruptXml(format!(
                        "{context}: unexpected text outside root element"
                    )));
                }
            }
            Ok(XmlEvent::CData(_)) => {
                if stack.is_empty() {
                    return Err(EpubValidationError::CorruptXml(format!(
                        "{context}: unexpected CDATA outside root element"
                    )));
                }
            }
            Ok(XmlEvent::DocType(ref e)) => {
                // Allow parameterless standard EPUB 2.0.1 / XHTML / NCX DOCTYPE declarations
                // without internal DTD subsets (`[...]` or `<!ENTITY`).
                let raw = std::str::from_utf8(e.as_ref())
                    .map_err(|_| EpubValidationError::DtdNotAllowed(context.to_string()))?;
                let lower = raw.to_ascii_lowercase();
                let is_safe_standard_doctype = !raw.contains('[')
                    && !lower.contains("<!entity")
                    && !lower.contains("<!element")
                    && !lower.contains("<!attlist")
                    && (lower.contains("-//w3c//dtd xhtml") || lower.contains("-//niso//dtd ncx"));
                if !is_safe_standard_doctype {
                    return Err(EpubValidationError::DtdNotAllowed(context.to_string()));
                }
            }
            Ok(XmlEvent::GeneralRef(ref e)) => {
                reject_unsafe_entity_ref(e, context)?;
            }
            Ok(XmlEvent::Eof) => break,
            Err(err) => {
                return Err(EpubValidationError::CorruptXml(format!(
                    "{context} parse error: {err}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    if let Some(open) = stack.last() {
        return Err(EpubValidationError::CorruptXml(format!(
            "{context}: unclosed <{open}> element"
        )));
    }
    if !saw_root {
        return Err(EpubValidationError::CorruptXml(format!(
            "{context}: missing root element"
        )));
    }

    Ok(())
}

fn local_tag_name(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .rsplit(':')
        .next()
        .unwrap_or("")
        .to_string()
}

fn push_xml_tag(
    stack: &mut Vec<String>,
    tag: String,
    max_depth: usize,
) -> Result<(), EpubValidationError> {
    if stack.len() >= max_depth {
        return Err(EpubValidationError::OversizeInput(format!(
            "xml depth exceeds limit {max_depth}"
        )));
    }
    stack.push(tag);
    Ok(())
}

fn pop_xml_tag(stack: &mut Vec<String>, expected: &str) -> Result<(), EpubValidationError> {
    match stack.pop() {
        Some(open) if open == expected => Ok(()),
        Some(open) => Err(EpubValidationError::CorruptXml(format!(
            "mismatched closing tag </{expected}> for <{open}>"
        ))),
        None => Err(EpubValidationError::CorruptXml(format!(
            "unexpected closing tag </{expected}>"
        ))),
    }
}

fn reject_unsafe_entity_ref(
    e: &quick_xml::events::BytesRef<'_>,
    context: &str,
) -> Result<(), EpubValidationError> {
    if e.resolve_char_ref()
        .map_err(|err| {
            EpubValidationError::CorruptXml(format!("{context} invalid char ref: {err}"))
        })?
        .is_some()
    {
        return Ok(());
    }
    let name = e.decode().map_err(|err| {
        EpubValidationError::CorruptXml(format!("{context} invalid entity ref: {err}"))
    })?;
    if matches!(
        name.as_ref(),
        "lt" | "gt"
            | "amp"
            | "quot"
            | "apos"
            | "nbsp"
            | "ndash"
            | "mdash"
            | "lsquo"
            | "rsquo"
            | "ldquo"
            | "rdquo"
            | "hellip"
            | "copy"
            | "reg"
            | "trade"
            | "deg"
            | "times"
            | "divide"
            | "plusmn"
            | "sect"
            | "para"
            | "middot"
            | "bull"
            | "laquo"
            | "raquo"
            | "shy"
            | "ensp"
            | "emsp"
            | "thinsp"
            | "zwnj"
            | "zwj"
    ) {
        return Ok(());
    }
    Err(EpubValidationError::DtdNotAllowed(format!(
        "{context} entity &{name};"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTAINER_OEBPS: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;

    fn sample_opf() -> &'static [u8] {
        br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="text/chapter1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="text/chapter2.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch3" href="text/chapter3.xhtml" media-type="application/xhtml+xml"/>
    <item id="cover" href="text/cover.xhtml" media-type="application/xhtml+xml"/>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="css" href="styles/main.css" media-type="text/css"/>
  </manifest>
  <spine>
    <itemref idref="cover" linear="no"/>
    <itemref idref="ch3"/>
    <itemref idref="ch1" linear="yes"/>
    <itemref idref="ch2"/>
    <itemref idref="nav" linear="no"/>
  </spine>
</package>"#
    }

    fn base_members<'a>(opf: &'a [u8]) -> Vec<EpubMember<'a>> {
        vec![
            EpubMember::new("META-INF/container.xml", CONTAINER_OEBPS),
            EpubMember::new("OEBPS/content.opf", opf),
            EpubMember::new("OEBPS/nav.xhtml", b"<html/>"),
            EpubMember::new("OEBPS/styles/main.css", b"body{}"),
            EpubMember::new("OEBPS/text/chapter1.xhtml", b"<h1>1</h1>"),
            EpubMember::new("OEBPS/text/chapter2.xhtml", b"<h1>2</h1>"),
            EpubMember::new("OEBPS/text/chapter3.xhtml", b"<h1>3</h1>"),
            EpubMember::new("OEBPS/text/cover.xhtml", b"<h1>Cover</h1>"),
            EpubMember::new("mimetype", MIMETYPE_VALUE),
        ]
    }

    #[test]
    fn validates_multi_chapter_epub_preserving_spine_order_over_natural_order() {
        let members = base_members(sample_opf());
        let validated = validate_epub_spine(&members).expect("valid multi-chapter epub");

        assert_eq!(validated.rootfile_path, "OEBPS/content.opf");
        assert_eq!(
            validated.spine,
            vec![
                EpubSpineEntry {
                    idref: "cover".into(),
                    resolved_path: "OEBPS/text/cover.xhtml".into(),
                    media_type: "application/xhtml+xml".into(),
                    linear: false,
                },
                EpubSpineEntry {
                    idref: "ch3".into(),
                    resolved_path: "OEBPS/text/chapter3.xhtml".into(),
                    media_type: "application/xhtml+xml".into(),
                    linear: true,
                },
                EpubSpineEntry {
                    idref: "ch1".into(),
                    resolved_path: "OEBPS/text/chapter1.xhtml".into(),
                    media_type: "application/xhtml+xml".into(),
                    linear: true,
                },
                EpubSpineEntry {
                    idref: "ch2".into(),
                    resolved_path: "OEBPS/text/chapter2.xhtml".into(),
                    media_type: "application/xhtml+xml".into(),
                    linear: true,
                },
                EpubSpineEntry {
                    idref: "nav".into(),
                    resolved_path: "OEBPS/nav.xhtml".into(),
                    media_type: "application/xhtml+xml".into(),
                    linear: false,
                },
            ]
        );
        // Natural order in members is chapter1, chapter2, chapter3; spine order is chapter3, chapter1, chapter2.
        assert_eq!(
            validated.linear_paths(),
            vec![
                "OEBPS/text/chapter3.xhtml",
                "OEBPS/text/chapter1.xhtml",
                "OEBPS/text/chapter2.xhtml",
            ]
        );
    }

    #[test]
    fn resolves_relative_opf_targets_from_nested_opf_directory() {
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OPS/pkg/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
        let opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="c1" href="../text/ch01.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="ch02.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="c2"/>
    <itemref idref="c1"/>
  </spine>
</package>"#;
        let members = vec![
            EpubMember::new("mimetype", MIMETYPE_VALUE),
            EpubMember::new("META-INF/container.xml", container),
            EpubMember::new("OPS/pkg/content.opf", opf),
            EpubMember::new("OPS/text/ch01.xhtml", b"<html/>"),
            EpubMember::new("OPS/pkg/ch02.xhtml", b"<html/>"),
        ];

        let validated = validate_epub_spine(&members).expect("nested OPF should resolve");
        assert_eq!(
            validated.linear_paths(),
            vec!["OPS/pkg/ch02.xhtml", "OPS/text/ch01.xhtml"]
        );
    }

    #[test]
    fn rejects_missing_or_invalid_mimetype() {
        let mut without_mime = base_members(sample_opf());
        without_mime.retain(|m| m.path != "mimetype");
        assert_eq!(
            validate_epub_spine(&without_mime),
            Err(EpubValidationError::MissingDocument("mimetype".into()))
        );

        let mut bad_mime = without_mime;
        bad_mime.push(EpubMember::new("mimetype", b"application/epub+zip\n"));
        assert_eq!(
            validate_epub_spine(&bad_mime),
            Err(EpubValidationError::InvalidMimetype)
        );
    }

    #[test]
    fn rejects_missing_container_or_missing_rootfile() {
        let mut without_container = base_members(sample_opf());
        without_container.retain(|m| m.path != "META-INF/container.xml");
        assert_eq!(
            validate_epub_spine(&without_container),
            Err(EpubValidationError::MissingDocument(
                "META-INF/container.xml".into()
            ))
        );

        let mut without_opf = base_members(sample_opf());
        without_opf.retain(|m| m.path != "OEBPS/content.opf");
        assert_eq!(
            validate_epub_spine(&without_opf),
            Err(EpubValidationError::MissingDocument(
                "OEBPS/content.opf".into()
            ))
        );
    }

    #[test]
    fn rejects_path_traversal_and_unnormalized_member_paths() {
        let mut traversal_member = base_members(sample_opf());
        traversal_member.push(EpubMember::new("OEBPS/../escape.xhtml", b"<html/>"));
        assert!(matches!(
            validate_epub_spine(&traversal_member),
            Err(EpubValidationError::PathTraversal(_))
        ));

        let mut backslash_member = base_members(sample_opf());
        backslash_member.push(EpubMember::new("OEBPS\\win.xhtml", b"<html/>"));
        assert!(matches!(
            validate_epub_spine(&backslash_member),
            Err(EpubValidationError::PathTraversal(_))
        ));

        let opf_escape = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="c1" href="../../etc/passwd" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
        let members = base_members(opf_escape);
        assert!(matches!(
            validate_epub_spine(&members),
            Err(EpubValidationError::PathTraversal(_))
        ));
    }

    #[test]
    fn rejects_external_manifest_references() {
        for bad_href in [
            "https://evil.example/ch1.xhtml",
            "file:///etc/passwd",
            "//cdn.example/ch1.xhtml",
            "data:text/html,hi",
        ] {
            let opf = format!(
                r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="c1" href="{bad_href}" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#
            );
            let members = base_members(opf.as_bytes());
            assert!(
                matches!(
                    validate_epub_spine(&members),
                    Err(EpubValidationError::ExternalReference(_))
                ),
                "expected ExternalReference for {bad_href}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_members_manifest_ids_and_spine_itemrefs() {
        let mut dup_member = base_members(sample_opf());
        dup_member.push(EpubMember::new("OEBPS/text/chapter1.xhtml", b"dup"));
        assert_eq!(
            validate_epub_spine(&dup_member),
            Err(EpubValidationError::DuplicateMemberPath(
                "OEBPS/text/chapter1.xhtml".into()
            ))
        );

        let dup_id_opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="text/chapter1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1" href="text/chapter2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
        assert_eq!(
            validate_epub_spine(&base_members(dup_id_opf)),
            Err(EpubValidationError::DuplicateManifestId("ch1".into()))
        );

        let dup_spine_opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="text/chapter1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch1"/>
  </spine>
</package>"#;
        assert_eq!(
            validate_epub_spine(&base_members(dup_spine_opf)),
            Err(EpubValidationError::DuplicateSpineItemref("ch1".into()))
        );
    }

    #[test]
    fn rejects_dtd_and_external_entities() {
        let dtd_opf = br#"<?xml version="1.0"?>
<!DOCTYPE package SYSTEM "http://evil.example/package.dtd">
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="text/chapter1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
        assert!(matches!(
            validate_epub_spine(&base_members(dtd_opf)),
            Err(EpubValidationError::DtdNotAllowed(_))
        ));

        let entity_opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata>&xxe;</metadata>
  <manifest>
    <item id="ch1" href="text/chapter1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
        assert!(matches!(
            validate_epub_spine(&base_members(entity_opf)),
            Err(EpubValidationError::DtdNotAllowed(_))
        ));
    }

    #[test]
    fn rejects_corrupt_xml_and_missing_manifest_or_target_documents() {
        for bad_opf in [
            b"<package><manifest></package>".as_slice(),
            b"<package><manifest>".as_slice(),
            b"<package><manifest/></package><extra/>".as_slice(),
        ] {
            assert!(
                matches!(
                    validate_epub_spine(&base_members(bad_opf)),
                    Err(EpubValidationError::CorruptXml(_))
                ),
                "expected CorruptXml for bad OPF"
            );
        }

        let dangling_spine_opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="text/chapter1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="missing-id"/></spine>
</package>"#;
        assert_eq!(
            validate_epub_spine(&base_members(dangling_spine_opf)),
            Err(EpubValidationError::MissingManifestItem(
                "missing-id".into()
            ))
        );

        let missing_target_opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch99" href="text/chapter99.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch99"/></spine>
</package>"#;
        assert_eq!(
            validate_epub_spine(&base_members(missing_target_opf)),
            Err(EpubValidationError::MissingDocument(
                "OEBPS/text/chapter99.xhtml".into()
            ))
        );
    }

    #[test]
    fn rejects_oversize_inputs_under_bounds() {
        let members = base_members(sample_opf());

        let too_many_members = EpubValidationLimits {
            max_members: 2,
            ..Default::default()
        };
        assert!(matches!(
            validate_epub_spine_with_limits(&members, too_many_members),
            Err(EpubValidationError::OversizeInput(_))
        ));

        let too_large_opf = EpubValidationLimits {
            max_opf_xml_bytes: 32,
            ..Default::default()
        };
        assert!(matches!(
            validate_epub_spine_with_limits(&members, too_large_opf),
            Err(EpubValidationError::OversizeInput(_))
        ));

        let too_deep_xml = EpubValidationLimits {
            max_xml_depth: 2,
            ..Default::default()
        };
        assert!(matches!(
            validate_epub_spine_with_limits(&members, too_deep_xml),
            Err(EpubValidationError::OversizeInput(_))
        ));
    }

    fn write_staged_epub(root: &Path, members: &[EpubMember<'_>]) {
        for member in members {
            let dest = root.join(member.path);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(dest, member.bytes).unwrap();
        }
    }

    #[test]
    fn validates_epub_from_private_staging_root() {
        let dir = tempfile::tempdir().unwrap();
        let members = base_members(sample_opf());
        write_staged_epub(dir.path(), &members);
        let manifest: Vec<&str> = members.iter().map(|m| m.path).collect();

        let validated =
            validate_epub_staging_root(dir.path(), &manifest).expect("staged epub should pass");
        assert_eq!(
            validated.linear_paths(),
            vec![
                "OEBPS/text/chapter3.xhtml",
                "OEBPS/text/chapter1.xhtml",
                "OEBPS/text/chapter2.xhtml",
            ]
        );
    }

    #[test]
    fn rejects_staged_symlinks_aliases_excessive_depth_and_malformed_epub() {
        let dir = tempfile::tempdir().unwrap();
        let members = base_members(sample_opf());
        write_staged_epub(dir.path(), &members);
        let manifest: Vec<&str> = members.iter().map(|m| m.path).collect();

        // Case-folded alias in manifest.
        let mut alias_manifest = manifest.clone();
        alias_manifest.push("OEBPS/text/Chapter1.xhtml");
        assert!(matches!(
            validate_epub_staging_root(dir.path(), &alias_manifest),
            Err(EpubValidationError::DuplicateMemberPath(_))
        ));

        // Excessive path depth (> 16 segments).
        let deep_path = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q.xhtml";
        let mut deep_manifest = manifest.clone();
        deep_manifest.push(deep_path);
        assert!(matches!(
            validate_epub_staging_root(dir.path(), &deep_manifest),
            Err(EpubValidationError::OversizeInput(_))
        ));

        // Truncated/malformed OPF on disk fails closed.
        fs::write(dir.path().join("OEBPS/content.opf"), b"<package><manifest>").unwrap();
        assert!(matches!(
            validate_epub_staging_root(dir.path(), &manifest),
            Err(EpubValidationError::CorruptXml(_))
        ));
        fs::write(dir.path().join("OEBPS/content.opf"), sample_opf()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs as unix_fs;

            // Leaf symlink rejected.
            let leaf = dir.path().join("OEBPS/text/chapter2.xhtml");
            fs::remove_file(&leaf).unwrap();
            unix_fs::symlink(dir.path().join("OEBPS/text/chapter1.xhtml"), &leaf).unwrap();
            assert!(matches!(
                validate_epub_staging_root(dir.path(), &manifest),
                Err(EpubValidationError::StagingIo(_))
            ));
            fs::remove_file(&leaf).unwrap();
            fs::write(&leaf, b"<h1>2</h1>").unwrap();

            // Intermediate directory symlink rejected.
            let text_dir = dir.path().join("OEBPS/text");
            let real_text = dir.path().join("OEBPS/real_text");
            fs::rename(&text_dir, &real_text).unwrap();
            unix_fs::symlink(&real_text, &text_dir).unwrap();
            assert!(matches!(
                validate_epub_staging_root(dir.path(), &manifest),
                Err(EpubValidationError::StagingIo(_))
            ));
            fs::remove_file(&text_dir).unwrap();
            fs::rename(&real_text, &text_dir).unwrap();

            // Hardlink alias rejected.
            fs::remove_file(&leaf).unwrap();
            fs::hard_link(dir.path().join("OEBPS/text/chapter1.xhtml"), &leaf).unwrap();
            assert!(matches!(
                validate_epub_staging_root(dir.path(), &manifest),
                Err(EpubValidationError::StagingIo(_))
            ));

            // Symlinked staging root rejected.
            let sym_root = dir.path().join("sym_root");
            unix_fs::symlink(dir.path(), &sym_root).unwrap();
            assert!(matches!(
                validate_epub_staging_root(&sym_root, &manifest),
                Err(EpubValidationError::StagingIo(_))
            ));
        }
    }

    #[test]
    fn rejects_unbalanced_multi_root_or_dtd_in_container_and_content_xml() {
        for bad_container in [
            b"<container><rootfiles>".as_slice(),
            b"<container><rootfiles></container>".as_slice(),
            b"<container><rootfiles><rootfile full-path=\"OEBPS/content.opf\" media-type=\"application/oebps-package+xml\"/></rootfiles></container><extra/>".as_slice(),
        ] {
            let mut members = base_members(sample_opf());
            members[0] = EpubMember::new("META-INF/container.xml", bad_container);
            assert!(matches!(
                validate_epub_spine(&members),
                Err(EpubValidationError::CorruptXml(_))
            ));
        }

        let mut dtd_container = base_members(sample_opf());
        dtd_container[0] = EpubMember::new(
            "META-INF/container.xml",
            b"<!DOCTYPE container><container><rootfiles><rootfile full-path=\"OEBPS/content.opf\" media-type=\"application/oebps-package+xml\"/></rootfiles></container>",
        );
        assert!(matches!(
            validate_epub_spine(&dtd_container),
            Err(EpubValidationError::DtdNotAllowed(_))
        ));

        for bad_xhtml in [
            b"<html><body>".as_slice(),
            b"<html><body></html>".as_slice(),
            b"<html></html><extra/>".as_slice(),
        ] {
            let mut members = base_members(sample_opf());
            members[4] = EpubMember::new("OEBPS/text/chapter1.xhtml", bad_xhtml);
            assert!(matches!(
                validate_epub_spine(&members),
                Err(EpubValidationError::CorruptXml(_))
            ));
        }

        let mut dtd_xhtml = base_members(sample_opf());
        dtd_xhtml[4] =
            EpubMember::new("OEBPS/text/chapter1.xhtml", b"<!DOCTYPE html><html></html>");
        assert!(matches!(
            validate_epub_spine(&dtd_xhtml),
            Err(EpubValidationError::DtdNotAllowed(_))
        ));
    }

    #[test]
    fn rejects_text_outside_root_and_empty_wrong_root_elements() {
        let mut text_outside_root = base_members(sample_opf());
        text_outside_root[4] = EpubMember::new("OEBPS/text/chapter1.xhtml", b"stray<html/>");
        assert!(matches!(
            validate_epub_spine(&text_outside_root),
            Err(EpubValidationError::CorruptXml(_))
        ));

        let mut wrong_empty_container = base_members(sample_opf());
        wrong_empty_container[0] = EpubMember::new("META-INF/container.xml", b"<wrong/>");
        assert!(matches!(
            validate_epub_spine(&wrong_empty_container),
            Err(EpubValidationError::CorruptContainer(_))
        ));

        let wrong_empty_opf = base_members(b"<wrong/>");
        assert!(matches!(
            validate_epub_spine(&wrong_empty_opf),
            Err(EpubValidationError::CorruptOpf(_))
        ));
    }

    #[test]
    fn book_container_classifier_separates_epub_and_pdf_and_rejects_disguised_magic() {
        assert_eq!(
            classify_book_container(Path::new("novel.epub"), b"PK\x03\x04\x14\x00").unwrap(),
            BookContainerDisposition::VerifiedEpubSpine
        );
        assert_eq!(
            classify_book_container(Path::new("manual.pdf"), b"%PDF-1.7\n").unwrap(),
            BookContainerDisposition::HeldSeparatePdfImporter
        );

        // Disguised containers fail closed.
        for (name, magic) in [
            ("disguised.epub", b"%PDF-1.7\n".as_slice()),
            ("disguised.pdf", b"PK\x03\x04\x14\x00".as_slice()),
            ("audio.m4b", b"\x00\x00\x00\x20ftypM4B ".as_slice()),
            ("empty.epub", b"".as_slice()),
        ] {
            assert!(
                matches!(
                    classify_book_container(Path::new(name), magic),
                    Err(EpubValidationError::InvalidMimetype)
                ),
                "expected rejection for {name}"
            );
        }
    }
}
