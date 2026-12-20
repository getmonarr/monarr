//! Bounded in-memory validator for isolated, already-extracted archive page data.
//!
//! Security & architectural boundaries:
//! - No archive opening, no filesystem access, and no network I/O.
//! - Operates strictly on caller-supplied `(path, bytes)` slices and an expected page count.
//! - Normalizes safe relative paths, rejects traversal, duplicate normalized paths,
//!   ambiguous numeric reading-order indices, and unsupported formats.
//! - Enforces explicit encoded-byte, dimension, per-page pixel, and total decoded-RGBA
//!   budgets before decoding PNG, JPEG, or WebP images.

use image::{ImageFormat, ImageReader, Limits};
use monarr_core::reader_proof::ComicInfoIdentity;
use quick_xml::events::{BytesRef, Event as XmlEvent};
use quick_xml::Reader;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;

const MAX_STAGING_PATH_BYTES: usize = 512;
const MAX_STAGING_PATH_DEPTH: usize = 16;
const MAX_COMIC_INFO_BYTES: usize = 256 * 1024;
const MAX_COMIC_INFO_XML_DEPTH: usize = 32;
const MAX_COMIC_INFO_SERIES_BYTES: usize = 256;
const MAX_COMIC_INFO_NUMBER_BYTES: usize = 64;
const MAX_COMIC_INFO_VOLUME_BYTES: usize = 64;
const MAX_COMIC_INFO_LANGUAGE_ISO_BYTES: usize = 32;
const MAX_COMIC_INFO_FIELD_RAW_BYTES: usize = 4096;
const COMIC_INFO_PATH: &str = "ComicInfo.xml";

/// Default maximum number of pages allowed in a single volume validation call.
pub const DEFAULT_MAX_PAGES: usize = 2_048;
/// Default maximum encoded byte size for a single page (32 MiB).
pub const DEFAULT_MAX_ENCODED_BYTES_PER_PAGE: usize = 32 * 1024 * 1024;
/// Default maximum total encoded bytes across all pages in a volume (512 MiB).
pub const DEFAULT_MAX_TOTAL_ENCODED_BYTES: usize = 512 * 1024 * 1024;
/// Default maximum image width in pixels.
pub const DEFAULT_MAX_WIDTH: u32 = 16_384;
/// Default maximum image height in pixels.
pub const DEFAULT_MAX_HEIGHT: u32 = 16_384;
/// Default maximum pixel count per page (`width * height`, 64 megapixels).
pub const DEFAULT_MAX_PIXELS_PER_PAGE: u64 = 64_000_000;
/// Default maximum cumulative decoded RGBA8 bytes across all pages (1 GiB).
pub const DEFAULT_MAX_TOTAL_DECODED_RGBA_BYTES: usize = 1_024 * 1024 * 1024;

/// Borrowed archive member input passed by the caller after archive isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchivePageInput<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
}

/// Explicit container disposition for comics & manga archives under their actual extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IllustratedContainerDisposition {
    /// Verified `.cbz` ZIP container eligible for native page-order decoding proof.
    VerifiedCbzReaderNative,
    /// Valid `.cbr` RAR4/RAR5 archive held for confined archive handling / conversion;
    /// never extracted into the library root or treated as native reader bytes.
    ConfinedCbrHold { rar_version: u8 },
    /// Valid `.pdf` document held for a separately qualified PDF reader path.
    SeparatePdfReaderHold,
}

/// Recorded verification status for an image codec encountered inside an illustrated archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IllustratedPageCodecStatus {
    Verified,
    Retained,
    Unsupported,
}

/// Classify an illustrated page codec extension as verified, retained, or unsupported.
pub fn classify_page_codec(ext: &str) -> IllustratedPageCodecStatus {
    match ext
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "png" | "jpg" | "jpeg" | "webp" => IllustratedPageCodecStatus::Verified,
        _ => IllustratedPageCodecStatus::Unsupported,
    }
}

/// Classify an illustrated container by verifying that its extension matches its actual magic bytes.
///
/// - `.cbz` + ZIP magic -> `VerifiedCbzReaderNative`
/// - `.cbr` + RAR4/RAR5 magic -> `ConfinedCbrHold` (explicit confined handling/hold policy)
/// - `.pdf` + `%PDF-` magic -> `SeparatePdfReaderHold`
/// - Any extension/magic mismatch or unknown/empty header -> fail-closed `UnsupportedEntry`.
pub fn classify_illustrated_container(
    path: &Path,
    header: &[u8],
) -> Result<IllustratedContainerDisposition, IllustratedPageError> {
    let display = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("<container>")
        .to_string();
    if header.is_empty() {
        return Err(IllustratedPageError::UnsupportedEntry {
            path: display,
            reason: "empty container header",
        });
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let is_zip = header.starts_with(b"PK\x03\x04")
        || header.starts_with(b"PK\x05\x06")
        || header.starts_with(b"PK\x07\x08");
    let rar_version = if header.starts_with(b"Rar!\x1a\x07\x01\x00") {
        Some(5u8)
    } else if header.starts_with(b"Rar!\x1a\x07\x00") {
        Some(4u8)
    } else {
        None
    };
    let is_pdf = header.starts_with(b"%PDF-");

    match ext.as_str() {
        "cbz" if is_zip => Ok(IllustratedContainerDisposition::VerifiedCbzReaderNative),
        "cbz" => Err(IllustratedPageError::UnsupportedEntry {
            path: display,
            reason: "cbz extension does not match ZIP container magic",
        }),
        "cbr" => match rar_version {
            Some(ver) => Ok(IllustratedContainerDisposition::ConfinedCbrHold { rar_version: ver }),
            None => Err(IllustratedPageError::UnsupportedEntry {
                path: display,
                reason: "cbr extension does not match RAR4/RAR5 container magic",
            }),
        },
        "pdf" if is_pdf => Ok(IllustratedContainerDisposition::SeparatePdfReaderHold),
        "pdf" => Err(IllustratedPageError::UnsupportedEntry {
            path: display,
            reason: "pdf extension does not match PDF container magic",
        }),
        _ => Err(IllustratedPageError::UnsupportedEntry {
            path: display,
            reason: "unsupported illustrated container extension",
        }),
    }
}

/// Supported illustrated page image formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IllustratedImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl IllustratedImageFormat {
    pub const fn codec_status(self) -> IllustratedPageCodecStatus {
        IllustratedPageCodecStatus::Verified
    }

    const fn to_image_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Webp => ImageFormat::WebP,
        }
    }
}

/// Explicit resource budgets enforced before and during image decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageValidationBudgets {
    pub max_pages: usize,
    pub max_encoded_bytes_per_page: usize,
    pub max_total_encoded_bytes: usize,
    pub max_width: u32,
    pub max_height: u32,
    pub max_pixels_per_page: u64,
    pub max_total_decoded_rgba_bytes: usize,
}

impl PageValidationBudgets {
    pub const DEFAULT: Self = Self {
        max_pages: DEFAULT_MAX_PAGES,
        max_encoded_bytes_per_page: DEFAULT_MAX_ENCODED_BYTES_PER_PAGE,
        max_total_encoded_bytes: DEFAULT_MAX_TOTAL_ENCODED_BYTES,
        max_width: DEFAULT_MAX_WIDTH,
        max_height: DEFAULT_MAX_HEIGHT,
        max_pixels_per_page: DEFAULT_MAX_PIXELS_PER_PAGE,
        max_total_decoded_rgba_bytes: DEFAULT_MAX_TOTAL_DECODED_RGBA_BYTES,
    };
}

impl Default for PageValidationBudgets {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Validated metadata, encoded digest, and decoded RGBA8 pixel digest for a single page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedIllustratedPage {
    pub normalized_path: String,
    pub format: IllustratedImageFormat,
    pub width: u32,
    pub height: u32,
    pub encoded_bytes: usize,
    pub encoded_sha256: String,
    pub decoded_rgba_bytes: usize,
    pub rgba_sha256: String,
}

/// Validated illustrated volume ordered in natural numeric reading order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedIllustratedVolume {
    pub declared_page_count: usize,
    pub total_encoded_bytes: usize,
    pub total_decoded_rgba_bytes: usize,
    pub pages: Vec<ValidatedIllustratedPage>,
}

/// Validation failures for isolated archive page data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IllustratedPageError {
    InvalidPageCount {
        expected: usize,
        actual: usize,
    },
    UnsafePath {
        path: String,
        reason: &'static str,
    },
    DuplicateNormalizedPath {
        normalized_path: String,
    },
    UnsupportedEntry {
        path: String,
        reason: &'static str,
    },
    AmbiguousReadingOrder {
        first_path: String,
        second_path: String,
        reason: &'static str,
    },
    BudgetExceeded {
        path: String,
        reason: String,
    },
    DecodeFailed {
        path: String,
        reason: String,
    },
    StagingIo {
        path: String,
        reason: String,
    },
}

impl fmt::Display for IllustratedPageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPageCount { expected, actual } => {
                write!(
                    f,
                    "declared page count mismatch: expected {expected}, got {actual}"
                )
            }
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe archive member path '{path}': {reason}")
            }
            Self::DuplicateNormalizedPath { normalized_path } => {
                write!(f, "duplicate normalized page path '{normalized_path}'")
            }
            Self::UnsupportedEntry { path, reason } => {
                write!(f, "unsupported archive entry '{path}': {reason}")
            }
            Self::AmbiguousReadingOrder {
                first_path,
                second_path,
                reason,
            } => write!(
                f,
                "ambiguous reading order between '{first_path}' and '{second_path}': {reason}"
            ),
            Self::BudgetExceeded { path, reason } => {
                write!(f, "resource budget exceeded for '{path}': {reason}")
            }
            Self::DecodeFailed { path, reason } => {
                write!(f, "image decode failed for '{path}': {reason}")
            }
            Self::StagingIo { path, reason } => {
                write!(f, "staging validation failed for '{path}': {reason}")
            }
        }
    }
}

impl std::error::Error for IllustratedPageError {}

/// Parse and strictly validate `ComicInfo.xml` bytes, returning the declared
/// direct `<PageCount>` in `1..=DEFAULT_MAX_PAGES`.
///
/// Enforces bounded input size and XML nesting depth, rejects DTD/DOCTYPE,
/// custom entities, processing instructions, CDATA, malformed structure,
/// hidden nested text, missing or duplicate `<PageCount>`, and out-of-range
/// or non-integer values, while ignoring harmless metadata elements such as `<Title>`.
pub fn comic_info_page_count(bytes: &[u8]) -> Result<usize, IllustratedPageError> {
    let parsed = parse_comic_info(bytes, true, false)?;
    Ok(parsed
        .page_count
        .expect("required <PageCount> validated in parse_comic_info"))
}

/// Parse and strictly validate `ComicInfo.xml` bytes, returning optional
/// direct-child identity metadata (`Series`, `Number`, `Volume`, `LanguageISO`).
///
/// Shares the strict XML, size, depth, DTD, entity, and `PageCount` validation
/// rules with [`comic_info_page_count`], without requiring `<PageCount>` to be
/// present. Returns `Ok(None)` when no identity fields are present.
pub fn comic_info_identity(
    bytes: &[u8],
) -> Result<Option<ComicInfoIdentity>, IllustratedPageError> {
    let parsed = parse_comic_info(bytes, false, true)?;
    Ok(parsed.identity)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComicInfoIdentityField {
    Series,
    Number,
    Volume,
    LanguageIso,
}

impl ComicInfoIdentityField {
    fn from_local_tag(tag: &str) -> Option<Self> {
        match tag {
            "Series" => Some(Self::Series),
            "Number" => Some(Self::Number),
            "Volume" => Some(Self::Volume),
            "LanguageISO" => Some(Self::LanguageIso),
            _ => None,
        }
    }

    const fn tag_name(self) -> &'static str {
        match self {
            Self::Series => "Series",
            Self::Number => "Number",
            Self::Volume => "Volume",
            Self::LanguageIso => "LanguageISO",
        }
    }

    const fn max_bytes(self) -> usize {
        match self {
            Self::Series => MAX_COMIC_INFO_SERIES_BYTES,
            Self::Number => MAX_COMIC_INFO_NUMBER_BYTES,
            Self::Volume => MAX_COMIC_INFO_VOLUME_BYTES,
            Self::LanguageIso => MAX_COMIC_INFO_LANGUAGE_ISO_BYTES,
        }
    }
}

struct ParsedComicInfo {
    page_count: Option<usize>,
    identity: Option<ComicInfoIdentity>,
}

#[derive(Default)]
struct IdentitySlots {
    series: Option<String>,
    number: Option<String>,
    volume: Option<String>,
    language_iso: Option<String>,
}

impl IdentitySlots {
    fn slot_mut(&mut self, field: ComicInfoIdentityField) -> &mut Option<String> {
        match field {
            ComicInfoIdentityField::Series => &mut self.series,
            ComicInfoIdentityField::Number => &mut self.number,
            ComicInfoIdentityField::Volume => &mut self.volume,
            ComicInfoIdentityField::LanguageIso => &mut self.language_iso,
        }
    }

    fn into_identity(self) -> Result<Option<ComicInfoIdentity>, IllustratedPageError> {
        if self.series.is_none()
            && self.number.is_none()
            && self.volume.is_none()
            && self.language_iso.is_none()
        {
            return Ok(None);
        }
        let identity = ComicInfoIdentity {
            series: self.series,
            number: self.number,
            volume: self.volume,
            language_iso: self.language_iso,
        };
        identity.validate().map_err(|err| match err {
            monarr_core::MonarrError::Policy(_) => IllustratedPageError::BudgetExceeded {
                path: COMIC_INFO_PATH.to_string(),
                reason: "ComicInfo.xml identity metadata exceeds policy bounds".to_string(),
            },
            _ => IllustratedPageError::DecodeFailed {
                path: COMIC_INFO_PATH.to_string(),
                reason: "ComicInfo.xml identity metadata is invalid".to_string(),
            },
        })?;
        Ok(Some(identity))
    }
}

fn parse_comic_info(
    bytes: &[u8],
    require_page_count: bool,
    extract_identity: bool,
) -> Result<ParsedComicInfo, IllustratedPageError> {
    if bytes.is_empty() {
        return Err(IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: "ComicInfo.xml is empty".to_string(),
        });
    }
    if bytes.len() > MAX_COMIC_INFO_BYTES {
        return Err(IllustratedPageError::BudgetExceeded {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!(
                "ComicInfo.xml size {} bytes exceeds limit {MAX_COMIC_INFO_BYTES}",
                bytes.len()
            ),
        });
    }

    let xml = std::str::from_utf8(bytes).map_err(|_| IllustratedPageError::DecodeFailed {
        path: COMIC_INFO_PATH.to_string(),
        reason: "ComicInfo.xml is not valid UTF-8".to_string(),
    })?;
    let xml = xml.strip_prefix('\u{FEFF}').unwrap_or(xml);

    struct XmlFrame {
        tag: String,
        has_text: bool,
        has_children: bool,
    }

    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<XmlFrame> = Vec::new();
    let mut saw_root = false;
    let mut page_count_raw: Option<String> = None;
    let mut in_page_count = false;
    let mut saw_page_count_text = false;
    let mut identity_slots = IdentitySlots::default();
    let mut active_identity_field: Option<(ComicInfoIdentityField, String)> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Decl(_)) => {
                if saw_root || !stack.is_empty() {
                    return Err(IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: "unexpected XML declaration inside or after root element"
                            .to_string(),
                    });
                }
            }
            Ok(XmlEvent::DocType(_)) => {
                return Err(IllustratedPageError::DecodeFailed {
                    path: COMIC_INFO_PATH.to_string(),
                    reason: "DTD/DOCTYPE declarations are not allowed in ComicInfo.xml".to_string(),
                });
            }
            Ok(XmlEvent::PI(_)) => {
                return Err(IllustratedPageError::DecodeFailed {
                    path: COMIC_INFO_PATH.to_string(),
                    reason: "processing instructions are not allowed in ComicInfo.xml".to_string(),
                });
            }
            Ok(XmlEvent::Comment(_)) => {
                if in_page_count {
                    return Err(IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: "comments are not allowed inside <PageCount>".to_string(),
                    });
                }
                if let Some((field, _)) = active_identity_field {
                    return Err(IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: format!("comments are not allowed inside <{}>", field.tag_name()),
                    });
                }
            }
            Ok(XmlEvent::Start(ref e)) => {
                let local = comic_info_local_tag_name(e.name().as_ref());
                if local.is_empty() {
                    return Err(IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: "empty XML element name".to_string(),
                    });
                }
                if stack.is_empty() {
                    if saw_root {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: "multiple root elements in ComicInfo.xml".to_string(),
                        });
                    }
                    if local != "ComicInfo" {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "unexpected root element <{local}>, expected <ComicInfo>"
                            ),
                        });
                    }
                    saw_root = true;
                } else {
                    if in_page_count {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "nested element <{local}> is not allowed inside <PageCount>"
                            ),
                        });
                    }
                    if let Some((field, _)) = active_identity_field {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "nested element <{local}> is not allowed inside <{}>",
                                field.tag_name()
                            ),
                        });
                    }
                    let parent = stack.last_mut().expect("non-empty stack checked above");
                    if parent.has_text {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "mixed text and child element <{local}> in <{}>",
                                parent.tag
                            ),
                        });
                    }
                    parent.has_children = true;
                    if local == "PageCount" {
                        if stack.len() != 1 {
                            return Err(IllustratedPageError::DecodeFailed {
                                path: COMIC_INFO_PATH.to_string(),
                                reason: "<PageCount> must be a direct child of <ComicInfo>"
                                    .to_string(),
                            });
                        }
                        if page_count_raw.is_some() {
                            return Err(IllustratedPageError::DecodeFailed {
                                path: COMIC_INFO_PATH.to_string(),
                                reason: "duplicate <PageCount> element in ComicInfo.xml"
                                    .to_string(),
                            });
                        }
                        in_page_count = true;
                        saw_page_count_text = false;
                    } else if extract_identity {
                        if let Some(field) = ComicInfoIdentityField::from_local_tag(&local) {
                            if stack.len() != 1 {
                                return Err(IllustratedPageError::DecodeFailed {
                                    path: COMIC_INFO_PATH.to_string(),
                                    reason: format!(
                                        "<{}> must be a direct child of <ComicInfo>",
                                        field.tag_name()
                                    ),
                                });
                            }
                            if identity_slots.slot_mut(field).is_some() {
                                return Err(IllustratedPageError::DecodeFailed {
                                    path: COMIC_INFO_PATH.to_string(),
                                    reason: format!(
                                        "duplicate <{}> element in ComicInfo.xml",
                                        field.tag_name()
                                    ),
                                });
                            }
                            active_identity_field = Some((field, String::new()));
                        }
                    }
                }
                if stack.len() >= MAX_COMIC_INFO_XML_DEPTH {
                    return Err(IllustratedPageError::BudgetExceeded {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: format!(
                            "ComicInfo.xml nesting depth exceeds limit {MAX_COMIC_INFO_XML_DEPTH}"
                        ),
                    });
                }
                stack.push(XmlFrame {
                    tag: local,
                    has_text: false,
                    has_children: false,
                });
            }
            Ok(XmlEvent::Empty(ref e)) => {
                let local = comic_info_local_tag_name(e.name().as_ref());
                if local.is_empty() {
                    return Err(IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: "empty XML element name".to_string(),
                    });
                }
                if stack.is_empty() {
                    if saw_root {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: "multiple root elements in ComicInfo.xml".to_string(),
                        });
                    }
                    if local != "ComicInfo" {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "unexpected root element <{local}>, expected <ComicInfo>"
                            ),
                        });
                    }
                    saw_root = true;
                } else {
                    if in_page_count {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "nested element <{local}/> is not allowed inside <PageCount>"
                            ),
                        });
                    }
                    if let Some((field, _)) = active_identity_field {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "nested element <{local}/> is not allowed inside <{}>",
                                field.tag_name()
                            ),
                        });
                    }
                    let parent = stack.last_mut().expect("non-empty stack checked above");
                    if parent.has_text {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "mixed text and child element <{local}/> in <{}>",
                                parent.tag
                            ),
                        });
                    }
                    parent.has_children = true;
                    if local == "PageCount" {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: "<PageCount/> must be a non-empty direct child of <ComicInfo>"
                                .to_string(),
                        });
                    }
                    if extract_identity {
                        if let Some(_field) = ComicInfoIdentityField::from_local_tag(&local) {
                            // Empty self-closing identity tags like `<Volume/>` or `<LanguageISO/>`
                            // are common in real CBZ ComicInfo.xml files; treat them as absent (`None`).
                        }
                    }
                }
                if stack.len() + 1 > MAX_COMIC_INFO_XML_DEPTH {
                    return Err(IllustratedPageError::BudgetExceeded {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: format!(
                            "ComicInfo.xml nesting depth exceeds limit {MAX_COMIC_INFO_XML_DEPTH}"
                        ),
                    });
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let expected = comic_info_local_tag_name(e.name().as_ref());
                match stack.pop() {
                    Some(frame) if frame.tag == expected => {
                        if in_page_count && stack.len() == 1 {
                            if !saw_page_count_text {
                                return Err(IllustratedPageError::DecodeFailed {
                                    path: COMIC_INFO_PATH.to_string(),
                                    reason: "<PageCount> element is empty".to_string(),
                                });
                            }
                            in_page_count = false;
                        } else if stack.len() == 1 {
                            if let Some((field, raw)) = active_identity_field.take() {
                                if !raw.trim().is_empty() {
                                    let value = finalize_identity_field(field, &raw)?;
                                    *identity_slots.slot_mut(field) = Some(value);
                                }
                            }
                        }
                    }
                    Some(frame) => {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!(
                                "mismatched closing tag </{expected}> for <{}>",
                                frame.tag
                            ),
                        });
                    }
                    None => {
                        return Err(IllustratedPageError::DecodeFailed {
                            path: COMIC_INFO_PATH.to_string(),
                            reason: format!("unexpected closing tag </{expected}>"),
                        });
                    }
                }
            }
            Ok(XmlEvent::Text(ref e)) => {
                let text = std::str::from_utf8(e.as_ref()).map_err(|_| {
                    IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: "ComicInfo.xml text is not valid UTF-8".to_string(),
                    }
                })?;
                let has_non_ws = text.bytes().any(|b| !b.is_ascii_whitespace());
                if has_non_ws || active_identity_field.is_some() {
                    if stack.is_empty() {
                        if has_non_ws {
                            return Err(IllustratedPageError::DecodeFailed {
                                path: COMIC_INFO_PATH.to_string(),
                                reason: "unexpected text outside <ComicInfo> root element"
                                    .to_string(),
                            });
                        }
                    } else if stack.len() != 2 {
                        if has_non_ws {
                            return Err(IllustratedPageError::DecodeFailed {
                                path: COMIC_INFO_PATH.to_string(),
                                reason:
                                    "unexpected hidden nested or root-level text in ComicInfo.xml"
                                        .to_string(),
                            });
                        }
                    } else {
                        let frame = stack.last_mut().expect("stack.len() == 2 checked above");
                        if frame.has_children {
                            if has_non_ws {
                                return Err(IllustratedPageError::DecodeFailed {
                                    path: COMIC_INFO_PATH.to_string(),
                                    reason: format!(
                                        "mixed child elements and text in <{}>",
                                        frame.tag
                                    ),
                                });
                            }
                        } else {
                            if has_non_ws {
                                frame.has_text = true;
                            }
                            if in_page_count && has_non_ws {
                                if saw_page_count_text {
                                    return Err(IllustratedPageError::DecodeFailed {
                                        path: COMIC_INFO_PATH.to_string(),
                                        reason: "ambiguous segmented text inside <PageCount>"
                                            .to_string(),
                                    });
                                }
                                saw_page_count_text = true;
                                page_count_raw = Some(text.trim().to_string());
                            } else if let Some((field, ref mut value_buf)) = active_identity_field {
                                push_identity_str(field, value_buf, text)?;
                            }
                        }
                    }
                }
            }
            Ok(XmlEvent::CData(_)) => {
                return Err(IllustratedPageError::DecodeFailed {
                    path: COMIC_INFO_PATH.to_string(),
                    reason: "CDATA sections are not allowed in ComicInfo.xml".to_string(),
                });
            }
            Ok(XmlEvent::GeneralRef(ref e)) => {
                let resolved_char = resolve_comic_info_entity_ref(e)?;
                if stack.len() != 2 || in_page_count {
                    return Err(IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: "unexpected entity or character reference in ComicInfo.xml"
                            .to_string(),
                    });
                }
                let frame = stack.last_mut().expect("stack.len() == 2 checked above");
                if frame.has_children {
                    return Err(IllustratedPageError::DecodeFailed {
                        path: COMIC_INFO_PATH.to_string(),
                        reason: format!("mixed child elements and text in <{}>", frame.tag),
                    });
                }
                frame.has_text = true;
                if let Some((field, ref mut value_buf)) = active_identity_field {
                    let mut encoded = [0u8; 4];
                    push_identity_str(field, value_buf, resolved_char.encode_utf8(&mut encoded))?;
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(err) => {
                return Err(IllustratedPageError::DecodeFailed {
                    path: COMIC_INFO_PATH.to_string(),
                    reason: format!("ComicInfo.xml parse error: {err}"),
                });
            }
        }
        buf.clear();
    }

    if let Some(open) = stack.last() {
        return Err(IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!("unclosed <{}> element in ComicInfo.xml", open.tag),
        });
    }
    if !saw_root {
        return Err(IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: "missing <ComicInfo> root element".to_string(),
        });
    }

    let page_count = match page_count_raw {
        Some(raw) => Some(validate_parsed_page_count(&raw)?),
        None if require_page_count => {
            return Err(IllustratedPageError::DecodeFailed {
                path: COMIC_INFO_PATH.to_string(),
                reason: "missing direct <PageCount> element in ComicInfo.xml".to_string(),
            });
        }
        None => None,
    };

    let identity = if extract_identity {
        identity_slots.into_identity()?
    } else {
        None
    };

    Ok(ParsedComicInfo {
        page_count,
        identity,
    })
}

fn push_identity_str(
    field: ComicInfoIdentityField,
    buf: &mut String,
    text: &str,
) -> Result<(), IllustratedPageError> {
    if buf.len().saturating_add(text.len()) > MAX_COMIC_INFO_FIELD_RAW_BYTES {
        return Err(IllustratedPageError::BudgetExceeded {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!(
                "ComicInfo.xml <{}> exceeds maximum raw length",
                field.tag_name()
            ),
        });
    }
    buf.push_str(text);
    Ok(())
}

fn finalize_identity_field(
    field: ComicInfoIdentityField,
    raw: &str,
) -> Result<String, IllustratedPageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!("<{}> element is empty", field.tag_name()),
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!(
                "<{}> contains disallowed control characters",
                field.tag_name()
            ),
        });
    }
    if trimmed.len() > field.max_bytes() {
        return Err(IllustratedPageError::BudgetExceeded {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!(
                "ComicInfo.xml <{}> exceeds maximum length of {} bytes",
                field.tag_name(),
                field.max_bytes()
            ),
        });
    }
    Ok(trimmed.to_string())
}

fn validate_parsed_page_count(raw: &str) -> Result<usize, IllustratedPageError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!("invalid <PageCount> integer value '{raw}'"),
        });
    }
    let count = raw
        .parse::<usize>()
        .map_err(|_| IllustratedPageError::BudgetExceeded {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!("ComicInfo.xml <PageCount> '{raw}' overflows integer bounds"),
        })?;
    if count == 0 {
        return Err(IllustratedPageError::InvalidPageCount {
            expected: 0,
            actual: 0,
        });
    }
    if count > DEFAULT_MAX_PAGES {
        return Err(IllustratedPageError::BudgetExceeded {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!(
                "ComicInfo.xml <PageCount> {count} exceeds max_pages {DEFAULT_MAX_PAGES}"
            ),
        });
    }
    Ok(count)
}

fn comic_info_local_tag_name(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .rsplit(':')
        .next()
        .unwrap_or("")
        .to_string()
}

fn resolve_comic_info_entity_ref(e: &BytesRef<'_>) -> Result<char, IllustratedPageError> {
    if let Some(ch) = e
        .resolve_char_ref()
        .map_err(|err| IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!("invalid character reference in ComicInfo.xml: {err}"),
        })?
    {
        if ch.is_control() {
            return Err(IllustratedPageError::DecodeFailed {
                path: COMIC_INFO_PATH.to_string(),
                reason: "control character reference is not allowed in ComicInfo.xml".to_string(),
            });
        }
        return Ok(ch);
    }
    let name = e
        .decode()
        .map_err(|err| IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: format!("invalid entity reference in ComicInfo.xml: {err}"),
        })?;
    match name.as_ref() {
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "amp" => Ok('&'),
        "quot" => Ok('"'),
        "apos" => Ok('\''),
        _ => Err(IllustratedPageError::DecodeFailed {
            path: COMIC_INFO_PATH.to_string(),
            reason: "unsafe entity reference in ComicInfo.xml".to_string(),
        }),
    }
}

/// Validate isolated archive member pages against [`PageValidationBudgets::DEFAULT`].
///
/// Pages are normalized, checked for uniqueness and unambiguous natural numeric reading
/// order (`1, 2, 10`), decoded to RGBA8 within explicit dimension/byte/pixel budgets,
/// and returned with per-page dimensions and SHA-256 digests of decoded RGBA bytes.
pub fn validate_illustrated_pages(
    entries: &[ArchivePageInput<'_>],
    expected_page_count: usize,
) -> Result<ValidatedIllustratedVolume, IllustratedPageError> {
    validate_illustrated_pages_with_budgets(
        entries,
        expected_page_count,
        PageValidationBudgets::DEFAULT,
    )
}

/// Validate an already-extracted private staging root and manifest of safe relative
/// file names against [`PageValidationBudgets::DEFAULT`].
pub fn validate_illustrated_staging_root<S: AsRef<str>>(
    staging_root: &Path,
    manifest: &[S],
    expected_page_count: usize,
) -> Result<ValidatedIllustratedVolume, IllustratedPageError> {
    validate_illustrated_staging_root_with_budgets(
        staging_root,
        manifest,
        expected_page_count,
        PageValidationBudgets::DEFAULT,
    )
}

/// Validate an already-extracted private staging root and manifest of safe relative
/// file names with caller-specified [`PageValidationBudgets`].
///
/// Rejects symlinks at every path component, hardlink/case-folded/inode aliases,
/// excessive page counts, path depth, total encoded/decoded budgets, unsupported
/// formats, and incomplete or truncated reads before publishing.
pub fn validate_illustrated_staging_root_with_budgets<S: AsRef<str>>(
    staging_root: &Path,
    manifest: &[S],
    expected_page_count: usize,
    budgets: PageValidationBudgets,
) -> Result<ValidatedIllustratedVolume, IllustratedPageError> {
    if expected_page_count == 0 || manifest.len() != expected_page_count {
        return Err(IllustratedPageError::InvalidPageCount {
            expected: expected_page_count,
            actual: manifest.len(),
        });
    }
    if manifest.len() > budgets.max_pages {
        return Err(IllustratedPageError::BudgetExceeded {
            path: "<volume>".to_string(),
            reason: format!(
                "page count {} exceeds max_pages {}",
                manifest.len(),
                budgets.max_pages
            ),
        });
    }

    validate_private_staging_dir(staging_root)?;

    let mut seen_fold_paths = HashSet::with_capacity(manifest.len());
    let mut validated_paths = Vec::with_capacity(manifest.len());
    for item in manifest {
        let rel = item.as_ref();
        validate_staging_relative_path(rel)?;
        let fold_key = rel.to_ascii_lowercase();
        if !seen_fold_paths.insert(fold_key) {
            return Err(IllustratedPageError::DuplicateNormalizedPath {
                normalized_path: rel.to_string(),
            });
        }
        validated_paths.push(rel);
    }

    let mut remaining_encoded_bytes = budgets.max_total_encoded_bytes;
    let mut seen_inodes = HashSet::with_capacity(validated_paths.len());
    let mut buffers: Vec<(&str, Vec<u8>)> = Vec::with_capacity(validated_paths.len());
    for rel in validated_paths {
        let bytes = read_staged_page_file(
            staging_root,
            rel,
            &budgets,
            &mut remaining_encoded_bytes,
            &mut seen_inodes,
        )?;
        buffers.push((rel, bytes));
    }

    let entries: Vec<ArchivePageInput<'_>> = buffers
        .iter()
        .map(|(path, bytes)| ArchivePageInput {
            path,
            bytes: bytes.as_slice(),
        })
        .collect();
    validate_illustrated_pages_with_budgets(&entries, expected_page_count, budgets)
}

/// Validate isolated archive member pages with caller-specified [`PageValidationBudgets`].
pub fn validate_illustrated_pages_with_budgets(
    entries: &[ArchivePageInput<'_>],
    expected_page_count: usize,
    budgets: PageValidationBudgets,
) -> Result<ValidatedIllustratedVolume, IllustratedPageError> {
    if expected_page_count == 0 || entries.len() != expected_page_count {
        return Err(IllustratedPageError::InvalidPageCount {
            expected: expected_page_count,
            actual: entries.len(),
        });
    }

    if entries.len() > budgets.max_pages {
        return Err(IllustratedPageError::BudgetExceeded {
            path: "<volume>".to_string(),
            reason: format!(
                "page count {} exceeds max_pages {}",
                entries.len(),
                budgets.max_pages
            ),
        });
    }

    let mut prepared = Vec::with_capacity(entries.len());
    let mut seen_paths = HashSet::with_capacity(entries.len());
    let mut total_encoded_bytes: usize = 0;

    for entry in entries {
        let normalized_path = normalize_safe_relative_path(entry.path)?;
        let fold_key = normalized_path.to_ascii_lowercase();
        if !seen_paths.insert(fold_key) {
            return Err(IllustratedPageError::DuplicateNormalizedPath { normalized_path });
        }

        let format = detect_supported_format(&normalized_path, entry.bytes)?;

        let encoded_len = entry.bytes.len();
        if encoded_len > budgets.max_encoded_bytes_per_page {
            return Err(IllustratedPageError::BudgetExceeded {
                path: normalized_path,
                reason: format!(
                    "encoded size {} bytes exceeds per-page limit {}",
                    encoded_len, budgets.max_encoded_bytes_per_page
                ),
            });
        }
        total_encoded_bytes = total_encoded_bytes
            .checked_add(encoded_len)
            .filter(|&sum| sum <= budgets.max_total_encoded_bytes)
            .ok_or_else(|| IllustratedPageError::BudgetExceeded {
                path: normalized_path.clone(),
                reason: format!(
                    "cumulative encoded size exceeds total limit {}",
                    budgets.max_total_encoded_bytes
                ),
            })?;

        let sort_key = NaturalPathKey::parse(&normalized_path);
        prepared.push(PreparedPage {
            normalized_path,
            format,
            bytes: entry.bytes,
            sort_key,
        });
    }

    // Sort in natural numeric reading order and reject any colliding reading-order keys.
    prepared.sort_by(|a, b| {
        a.sort_key
            .cmp(&b.sort_key)
            .then_with(|| a.normalized_path.cmp(&b.normalized_path))
    });

    for pair in prepared.windows(2) {
        if pair[0].sort_key == pair[1].sort_key {
            return Err(IllustratedPageError::AmbiguousReadingOrder {
                first_path: pair[0].normalized_path.clone(),
                second_path: pair[1].normalized_path.clone(),
                reason: "entries resolve to identical natural reading-order index",
            });
        }
    }

    let mut pages = Vec::with_capacity(prepared.len());
    let mut total_decoded_rgba_bytes: usize = 0;

    for item in prepared {
        let validated = decode_and_digest_page(
            &item.normalized_path,
            item.format,
            item.bytes,
            &budgets,
            total_decoded_rgba_bytes,
        )?;
        total_decoded_rgba_bytes = total_decoded_rgba_bytes
            .checked_add(validated.decoded_rgba_bytes)
            .ok_or_else(|| IllustratedPageError::BudgetExceeded {
                path: item.normalized_path,
                reason: "cumulative decoded RGBA size overflow".to_string(),
            })?;
        pages.push(validated);
    }

    Ok(ValidatedIllustratedVolume {
        declared_page_count: expected_page_count,
        total_encoded_bytes,
        total_decoded_rgba_bytes,
        pages,
    })
}

struct PreparedPage<'a> {
    normalized_path: String,
    format: IllustratedImageFormat,
    bytes: &'a [u8],
    sort_key: NaturalPathKey,
}

fn normalize_safe_relative_path(raw: &str) -> Result<String, IllustratedPageError> {
    if raw.is_empty() {
        return Err(IllustratedPageError::UnsafePath {
            path: raw.to_string(),
            reason: "empty path",
        });
    }
    if raw.bytes().any(|b| b == 0 || b.is_ascii_control()) {
        return Err(IllustratedPageError::UnsafePath {
            path: raw.to_string(),
            reason: "control or NUL byte in path",
        });
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(IllustratedPageError::UnsafePath {
            path: raw.to_string(),
            reason: "absolute or UNC path is not allowed",
        });
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(IllustratedPageError::UnsafePath {
            path: raw.to_string(),
            reason: "drive-prefixed path is not allowed",
        });
    }

    let mut segments = Vec::new();
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() {
            return Err(IllustratedPageError::UnsafePath {
                path: raw.to_string(),
                reason: "empty path segment or trailing separator",
            });
        }
        if seg == "." || seg == ".." {
            return Err(IllustratedPageError::UnsafePath {
                path: raw.to_string(),
                reason: "path traversal segment is not allowed",
            });
        }
        if seg.contains(':') {
            return Err(IllustratedPageError::UnsafePath {
                path: raw.to_string(),
                reason: "colon is not allowed in path segment",
            });
        }
        segments.push(seg);
    }

    Ok(segments.join("/"))
}

fn validate_staging_relative_path(raw: &str) -> Result<(), IllustratedPageError> {
    if raw.len() > MAX_STAGING_PATH_BYTES {
        return Err(IllustratedPageError::UnsafePath {
            path: raw.to_string(),
            reason: "path exceeds maximum length",
        });
    }
    if raw.contains('\\') {
        return Err(IllustratedPageError::UnsafePath {
            path: raw.to_string(),
            reason: "backslash is not allowed in staging manifest path",
        });
    }
    let normalized = normalize_safe_relative_path(raw)?;
    if normalized.split('/').count() > MAX_STAGING_PATH_DEPTH {
        return Err(IllustratedPageError::UnsafePath {
            path: raw.to_string(),
            reason: "path depth exceeds limit",
        });
    }
    Ok(())
}

fn validate_private_staging_dir(staging_root: &Path) -> Result<(), IllustratedPageError> {
    if staging_root.as_os_str().is_empty() {
        return Err(IllustratedPageError::StagingIo {
            path: "<staging_root>".to_string(),
            reason: "staging root path is empty".to_string(),
        });
    }
    let root_meta =
        fs::symlink_metadata(staging_root).map_err(|err| IllustratedPageError::StagingIo {
            path: staging_root.display().to_string(),
            reason: format!("unable to stat staging root: {err}"),
        })?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(IllustratedPageError::StagingIo {
            path: staging_root.display().to_string(),
            reason: "staging root must be a real directory, not a symlink".to_string(),
        });
    }
    Ok(())
}

fn read_staged_page_file(
    staging_root: &Path,
    rel_path: &str,
    budgets: &PageValidationBudgets,
    remaining_encoded_bytes: &mut usize,
    seen_inodes: &mut HashSet<(u64, u64)>,
) -> Result<Vec<u8>, IllustratedPageError> {
    let mut cur = staging_root.to_path_buf();
    let mut parts = rel_path.split('/').peekable();
    while let Some(comp) = parts.next() {
        cur.push(comp);
        let meta = fs::symlink_metadata(&cur).map_err(|err| IllustratedPageError::StagingIo {
            path: rel_path.to_string(),
            reason: format!("unable to stat component '{comp}': {err}"),
        })?;
        if meta.file_type().is_symlink() {
            return Err(IllustratedPageError::StagingIo {
                path: rel_path.to_string(),
                reason: format!("symlink rejected at component '{comp}'"),
            });
        }
        if parts.peek().is_some() {
            if !meta.file_type().is_dir() {
                return Err(IllustratedPageError::StagingIo {
                    path: rel_path.to_string(),
                    reason: format!("expected directory at component '{comp}'"),
                });
            }
            continue;
        }

        if !meta.file_type().is_file() {
            return Err(IllustratedPageError::StagingIo {
                path: rel_path.to_string(),
                reason: "expected regular file".to_string(),
            });
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Err(IllustratedPageError::StagingIo {
                    path: rel_path.to_string(),
                    reason: "hardlink alias rejected".to_string(),
                });
            }
            if !seen_inodes.insert((meta.dev(), meta.ino())) {
                return Err(IllustratedPageError::StagingIo {
                    path: rel_path.to_string(),
                    reason: "duplicate inode alias rejected".to_string(),
                });
            }
        }
        #[cfg(not(unix))]
        let _ = seen_inodes;

        let expected_len =
            usize::try_from(meta.len()).map_err(|_| IllustratedPageError::BudgetExceeded {
                path: rel_path.to_string(),
                reason: "staged file exceeds platform addressable size".to_string(),
            })?;
        if expected_len > budgets.max_encoded_bytes_per_page {
            return Err(IllustratedPageError::BudgetExceeded {
                path: rel_path.to_string(),
                reason: format!(
                    "encoded size {expected_len} bytes exceeds per-page limit {}",
                    budgets.max_encoded_bytes_per_page
                ),
            });
        }
        if expected_len > *remaining_encoded_bytes {
            return Err(IllustratedPageError::BudgetExceeded {
                path: rel_path.to_string(),
                reason: format!(
                    "cumulative encoded size exceeds total limit {}",
                    budgets.max_total_encoded_bytes
                ),
            });
        }

        let mut file = File::open(&cur).map_err(|err| IllustratedPageError::StagingIo {
            path: rel_path.to_string(),
            reason: format!("unable to open file: {err}"),
        })?;
        let fmeta = file
            .metadata()
            .map_err(|err| IllustratedPageError::StagingIo {
                path: rel_path.to_string(),
                reason: format!("unable to fstat file: {err}"),
            })?;
        if !fmeta.file_type().is_file() || fmeta.len() != meta.len() {
            return Err(IllustratedPageError::StagingIo {
                path: rel_path.to_string(),
                reason: "staged file changed during open".to_string(),
            });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fmeta.dev() != meta.dev() || fmeta.ino() != meta.ino() || fmeta.nlink() != 1 {
                return Err(IllustratedPageError::StagingIo {
                    path: rel_path.to_string(),
                    reason: "staged file changed identity or gained links during open".to_string(),
                });
            }
        }

        let mut buf = Vec::with_capacity(expected_len);
        let read_limit = (expected_len as u64).saturating_add(1);
        let bytes_read = Read::take(&mut file, read_limit)
            .read_to_end(&mut buf)
            .map_err(|err| IllustratedPageError::StagingIo {
                path: rel_path.to_string(),
                reason: format!("unable to read file: {err}"),
            })?;
        if bytes_read != expected_len || buf.len() != expected_len {
            return Err(IllustratedPageError::StagingIo {
                path: rel_path.to_string(),
                reason: format!(
                    "incomplete or truncated read: expected {expected_len} bytes, got {bytes_read}"
                ),
            });
        }

        *remaining_encoded_bytes -= expected_len;
        return Ok(buf);
    }

    Err(IllustratedPageError::UnsafePath {
        path: rel_path.to_string(),
        reason: "empty path",
    })
}

fn detect_supported_format(
    normalized_path: &str,
    bytes: &[u8],
) -> Result<IllustratedImageFormat, IllustratedPageError> {
    if bytes.is_empty() {
        return Err(IllustratedPageError::UnsupportedEntry {
            path: normalized_path.to_string(),
            reason: "empty entry payload",
        });
    }

    let file_name = normalized_path
        .rsplit('/')
        .next()
        .unwrap_or(normalized_path);
    let (_, ext) =
        file_name
            .rsplit_once('.')
            .ok_or_else(|| IllustratedPageError::UnsupportedEntry {
                path: normalized_path.to_string(),
                reason: "missing file extension",
            })?;

    let expected_by_ext = match ext.to_ascii_lowercase().as_str() {
        "png" => IllustratedImageFormat::Png,
        "jpg" | "jpeg" => IllustratedImageFormat::Jpeg,
        "webp" => IllustratedImageFormat::Webp,
        _ => {
            return Err(IllustratedPageError::UnsupportedEntry {
                path: normalized_path.to_string(),
                reason: "unsupported file extension",
            });
        }
    };

    let detected_by_magic = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(IllustratedImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(IllustratedImageFormat::Jpeg)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(IllustratedImageFormat::Webp)
    } else {
        None
    };

    match detected_by_magic {
        Some(actual) if actual == expected_by_ext => Ok(actual),
        Some(_) => Err(IllustratedPageError::UnsupportedEntry {
            path: normalized_path.to_string(),
            reason: "file extension does not match image header",
        }),
        None => Err(IllustratedPageError::UnsupportedEntry {
            path: normalized_path.to_string(),
            reason: "unrecognized or unsupported image signature",
        }),
    }
}

fn decode_and_digest_page(
    normalized_path: &str,
    format: IllustratedImageFormat,
    bytes: &[u8],
    budgets: &PageValidationBudgets,
    prior_decoded_rgba_bytes: usize,
) -> Result<ValidatedIllustratedPage, IllustratedPageError> {
    let image_format = format.to_image_format();

    let (width, height) = ImageReader::with_format(Cursor::new(bytes), image_format)
        .into_dimensions()
        .map_err(|err| IllustratedPageError::DecodeFailed {
            path: normalized_path.to_string(),
            reason: format!("failed to read image dimensions: {err}"),
        })?;

    if width == 0 || height == 0 {
        return Err(IllustratedPageError::DecodeFailed {
            path: normalized_path.to_string(),
            reason: "image has zero width or height".to_string(),
        });
    }

    if width > budgets.max_width || height > budgets.max_height {
        return Err(IllustratedPageError::BudgetExceeded {
            path: normalized_path.to_string(),
            reason: format!(
                "dimensions {width}x{height} exceed max {}x{}",
                budgets.max_width, budgets.max_height
            ),
        });
    }

    let pixel_count = u64::from(width) * u64::from(height);
    if pixel_count > budgets.max_pixels_per_page {
        return Err(IllustratedPageError::BudgetExceeded {
            path: normalized_path.to_string(),
            reason: format!(
                "pixel count {pixel_count} exceeds max_pixels_per_page {}",
                budgets.max_pixels_per_page
            ),
        });
    }

    let expected_rgba_u64 =
        pixel_count
            .checked_mul(4)
            .ok_or_else(|| IllustratedPageError::BudgetExceeded {
                path: normalized_path.to_string(),
                reason: "RGBA buffer size overflow".to_string(),
            })?;
    let expected_rgba_bytes =
        usize::try_from(expected_rgba_u64).map_err(|_| IllustratedPageError::BudgetExceeded {
            path: normalized_path.to_string(),
            reason: "RGBA buffer size exceeds platform addressable memory".to_string(),
        })?;

    let projected_total = prior_decoded_rgba_bytes
        .checked_add(expected_rgba_bytes)
        .ok_or_else(|| IllustratedPageError::BudgetExceeded {
            path: normalized_path.to_string(),
            reason: "cumulative decoded RGBA size overflow".to_string(),
        })?;
    if projected_total > budgets.max_total_decoded_rgba_bytes {
        return Err(IllustratedPageError::BudgetExceeded {
            path: normalized_path.to_string(),
            reason: format!(
                "cumulative decoded RGBA size {projected_total} exceeds limit {}",
                budgets.max_total_decoded_rgba_bytes
            ),
        });
    }

    // Enforce decoder allocation limits as a second line of defense.
    #[allow(clippy::field_reassign_with_default)]
    let mut limits = Limits::default();
    limits.max_image_width = Some(budgets.max_width);
    limits.max_image_height = Some(budgets.max_height);
    // Allow temporary decoder scratch overhead (e.g. RGB/YUV/filter buffers) up to 4x RGBA size
    // capped within u64.
    limits.max_alloc = Some(expected_rgba_u64.saturating_mul(4).max(64 * 1024));

    let mut reader = ImageReader::with_format(Cursor::new(bytes), image_format);
    reader.limits(limits);

    let decoded = reader
        .decode()
        .map_err(|err| IllustratedPageError::DecodeFailed {
            path: normalized_path.to_string(),
            reason: err.to_string(),
        })?;

    if decoded.width() != width || decoded.height() != height {
        return Err(IllustratedPageError::DecodeFailed {
            path: normalized_path.to_string(),
            reason: format!(
                "decoded dimensions {}x{} do not match header {}x{}",
                decoded.width(),
                decoded.height(),
                width,
                height
            ),
        });
    }

    let rgba_raw = decoded.into_rgba8().into_raw();
    if rgba_raw.len() != expected_rgba_bytes {
        return Err(IllustratedPageError::DecodeFailed {
            path: normalized_path.to_string(),
            reason: format!(
                "decoded RGBA byte length {} does not match expected {}",
                rgba_raw.len(),
                expected_rgba_bytes
            ),
        });
    }

    let mut encoded_hasher = Sha256::new();
    encoded_hasher.update(bytes);
    let encoded_sha256 = hex::encode(encoded_hasher.finalize());

    let mut hasher = Sha256::new();
    hasher.update(&rgba_raw);
    let rgba_sha256 = hex::encode(hasher.finalize());

    Ok(ValidatedIllustratedPage {
        normalized_path: normalized_path.to_string(),
        format,
        width,
        height,
        encoded_bytes: bytes.len(),
        encoded_sha256,
        decoded_rgba_bytes: rgba_raw.len(),
        rgba_sha256,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NaturalPathKey {
    segments: Vec<Vec<NaturalToken>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NaturalToken {
    /// Leading-zero-stripped base-10 digits (never empty; `"0"` represents zero).
    Number(String),
    /// Lowercased non-digit text run.
    Text(String),
}

impl Ord for NaturalToken {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for NaturalToken {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NaturalPathKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.segments.cmp(&other.segments)
    }
}

impl PartialOrd for NaturalPathKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl NaturalPathKey {
    fn parse(normalized_path: &str) -> Self {
        let parts: Vec<&str> = normalized_path.split('/').collect();
        let last_idx = parts.len().saturating_sub(1);
        let mut segments = Vec::with_capacity(parts.len());

        for (idx, part) in parts.into_iter().enumerate() {
            // Strip the image extension on the filename so `page1.png` and `page1.jpg`
            // share the same reading-order index and are caught as ambiguous.
            let target = if idx == last_idx {
                part.rsplit_once('.').map_or(part, |(stem, _)| stem)
            } else {
                part
            };
            segments.push(tokenize_natural(target));
        }

        Self { segments }
    }
}

fn tokenize_natural(input: &str) -> Vec<NaturalToken> {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();

    while let Some(&(start, ch)) = chars.peek() {
        if ch.is_ascii_digit() {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(pos, next_ch)) = chars.peek() {
                if next_ch.is_ascii_digit() {
                    end = pos + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let trimmed = input[start..end].trim_start_matches('0');
            let canonical = if trimmed.is_empty() { "0" } else { trimmed };
            tokens.push(NaturalToken::Number(canonical.to_string()));
        } else {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(pos, next_ch)) = chars.peek() {
                if !next_ch.is_ascii_digit() {
                    end = pos + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(NaturalToken::Text(input[start..end].to_ascii_lowercase()));
        }
    }

    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    fn synthesize_rgba_image(width: u32, height: u32, seed: u8) -> (RgbaImage, Vec<u8>, String) {
        let mut img = RgbaImage::new(width, height);
        for (y, row) in img.rows_mut().enumerate() {
            for (x, pixel) in row.enumerate() {
                let r = seed.wrapping_add((x * 17) as u8);
                let g = seed.wrapping_add((y * 31) as u8);
                let b = seed.wrapping_add(((x + y) * 13) as u8);
                *pixel = Rgba([r, g, b, 255]);
            }
        }
        let raw = img.as_raw().clone();
        let mut hasher = Sha256::new();
        hasher.update(&raw);
        let digest = hex::encode(hasher.finalize());
        (img, raw, digest)
    }

    fn encode_image(img: &RgbaImage, format: ImageFormat) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        match format {
            ImageFormat::Jpeg => {
                image::DynamicImage::ImageRgba8(img.clone())
                    .into_rgb8()
                    .write_to(&mut buf, format)
                    .expect("synthetic JPEG image encode should succeed");
            }
            _ => {
                img.write_to(&mut buf, format)
                    .expect("synthetic image encode should succeed");
            }
        }
        buf.into_inner()
    }

    fn sha256_hex_digest(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    #[test]
    fn validates_and_sorts_natural_numeric_order_across_supported_formats() {
        let (img1, raw1, digest1) = synthesize_rgba_image(4, 3, 10);
        let (img2, raw2, digest2) = synthesize_rgba_image(5, 4, 40);
        let (img10, _, _) = synthesize_rgba_image(6, 5, 90);

        let png1 = encode_image(&img1, ImageFormat::Png);
        let webp2 = encode_image(&img2, ImageFormat::WebP);
        let jpeg10 = encode_image(&img10, ImageFormat::Jpeg);

        // Provide out of natural order (10, 2, 1) and with backslash in path.
        let entries = [
            ArchivePageInput {
                path: "ch1/10.jpg",
                bytes: &jpeg10,
            },
            ArchivePageInput {
                path: "ch1\\2.webp",
                bytes: &webp2,
            },
            ArchivePageInput {
                path: "ch1/1.png",
                bytes: &png1,
            },
        ];

        let volume = validate_illustrated_pages(&entries, 3).expect("valid volume should pass");
        assert_eq!(volume.declared_page_count, 3);
        assert_eq!(volume.pages.len(), 3);

        let paths: Vec<&str> = volume
            .pages
            .iter()
            .map(|p| p.normalized_path.as_str())
            .collect();
        assert_eq!(paths, vec!["ch1/1.png", "ch1/2.webp", "ch1/10.jpg"]);

        assert_eq!(volume.pages[0].format, IllustratedImageFormat::Png);
        assert_eq!(volume.pages[0].width, 4);
        assert_eq!(volume.pages[0].height, 3);
        assert_eq!(volume.pages[0].encoded_bytes, png1.len());
        assert_eq!(volume.pages[0].encoded_sha256, sha256_hex_digest(&png1));
        assert_ne!(volume.pages[0].encoded_sha256, volume.pages[0].rgba_sha256);
        assert_eq!(volume.pages[0].decoded_rgba_bytes, raw1.len());
        assert_eq!(volume.pages[0].rgba_sha256, digest1);

        assert_eq!(volume.pages[1].format, IllustratedImageFormat::Webp);
        assert_eq!(volume.pages[1].width, 5);
        assert_eq!(volume.pages[1].height, 4);
        assert_eq!(volume.pages[1].encoded_bytes, webp2.len());
        assert_eq!(volume.pages[1].encoded_sha256, sha256_hex_digest(&webp2));
        assert_ne!(volume.pages[1].encoded_sha256, volume.pages[1].rgba_sha256);
        assert_eq!(volume.pages[1].decoded_rgba_bytes, raw2.len());
        assert_eq!(volume.pages[1].rgba_sha256, digest2);

        assert_eq!(volume.pages[2].format, IllustratedImageFormat::Jpeg);
        assert_eq!(volume.pages[2].width, 6);
        assert_eq!(volume.pages[2].height, 5);
        assert_eq!(volume.pages[2].encoded_bytes, jpeg10.len());
        assert_eq!(volume.pages[2].encoded_sha256, sha256_hex_digest(&jpeg10));
        assert_ne!(volume.pages[2].encoded_sha256, volume.pages[2].rgba_sha256);
        assert_eq!(volume.pages[2].decoded_rgba_bytes, 6 * 5 * 4);
        assert_eq!(volume.pages[2].rgba_sha256.len(), 64);
    }

    #[test]
    fn encodes_jpeg_as_rgb8_while_preserving_alpha_for_png_and_webp() {
        let (mut img_alpha, _, _) = synthesize_rgba_image(4, 3, 25);
        img_alpha.get_pixel_mut(0, 0).0[3] = 128;
        let alpha_raw = img_alpha.as_raw().clone();
        let mut hasher = Sha256::new();
        hasher.update(&alpha_raw);
        let alpha_digest = hex::encode(hasher.finalize());

        let png = encode_image(&img_alpha, ImageFormat::Png);
        let webp = encode_image(&img_alpha, ImageFormat::WebP);
        let jpeg = encode_image(&img_alpha, ImageFormat::Jpeg);

        let entries = [
            ArchivePageInput {
                path: "1.png",
                bytes: &png,
            },
            ArchivePageInput {
                path: "2.webp",
                bytes: &webp,
            },
            ArchivePageInput {
                path: "3.jpg",
                bytes: &jpeg,
            },
        ];

        let volume =
            validate_illustrated_pages(&entries, 3).expect("all supported formats should pass");
        assert_eq!(volume.pages[0].format, IllustratedImageFormat::Png);
        assert_eq!(volume.pages[0].encoded_sha256, sha256_hex_digest(&png));
        assert_eq!(volume.pages[0].rgba_sha256, alpha_digest);
        assert_eq!(volume.pages[1].format, IllustratedImageFormat::Webp);
        assert_eq!(volume.pages[1].encoded_sha256, sha256_hex_digest(&webp));
        assert_eq!(volume.pages[1].rgba_sha256, alpha_digest);
        assert_ne!(
            volume.pages[0].encoded_sha256,
            volume.pages[1].encoded_sha256
        );
        assert_ne!(volume.pages[0].encoded_sha256, volume.pages[0].rgba_sha256);
        assert_eq!(volume.pages[2].format, IllustratedImageFormat::Jpeg);
        assert_eq!(volume.pages[2].encoded_sha256, sha256_hex_digest(&jpeg));
        assert_eq!(volume.pages[2].width, 4);
        assert_eq!(volume.pages[2].height, 3);
        assert_eq!(volume.pages[2].decoded_rgba_bytes, 4 * 3 * 4);
    }

    #[test]
    fn rejects_traversal_and_unsafe_paths() {
        let (img, _, _) = synthesize_rgba_image(2, 2, 1);
        let png = encode_image(&img, ImageFormat::Png);

        for bad_path in [
            "../1.png",
            "ch1/../1.png",
            "./1.png",
            "/abs/1.png",
            "\\unc\\1.png",
            "C:\\1.png",
            "ch1/",
            "ch1//1.png",
            "",
        ] {
            let entries = [ArchivePageInput {
                path: bad_path,
                bytes: &png,
            }];
            let err = validate_illustrated_pages(&entries, 1).unwrap_err();
            assert!(
                matches!(err, IllustratedPageError::UnsafePath { .. }),
                "expected UnsafePath for {bad_path:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_normalized_names() {
        let (img, _, _) = synthesize_rgba_image(2, 2, 5);
        let png = encode_image(&img, ImageFormat::Png);

        let entries = [
            ArchivePageInput {
                path: "ch1\\Page01.png",
                bytes: &png,
            },
            ArchivePageInput {
                path: "ch1/page01.png",
                bytes: &png,
            },
        ];

        let err = validate_illustrated_pages(&entries, 2).unwrap_err();
        assert!(matches!(
            err,
            IllustratedPageError::DuplicateNormalizedPath { .. }
        ));
    }

    #[test]
    fn rejects_ambiguous_numeric_index() {
        let (img, _, _) = synthesize_rgba_image(2, 2, 7);
        let png = encode_image(&img, ImageFormat::Png);
        let webp = encode_image(&img, ImageFormat::WebP);

        let zero_padded_collision = [
            ArchivePageInput {
                path: "01.png",
                bytes: &png,
            },
            ArchivePageInput {
                path: "1.png",
                bytes: &png,
            },
        ];
        let err = validate_illustrated_pages(&zero_padded_collision, 2).unwrap_err();
        assert!(matches!(
            err,
            IllustratedPageError::AmbiguousReadingOrder { .. }
        ));

        let extension_collision = [
            ArchivePageInput {
                path: "page_1.png",
                bytes: &png,
            },
            ArchivePageInput {
                path: "page_1.webp",
                bytes: &webp,
            },
        ];
        let err2 = validate_illustrated_pages(&extension_collision, 2).unwrap_err();
        assert!(matches!(
            err2,
            IllustratedPageError::AmbiguousReadingOrder { .. }
        ));
    }

    #[test]
    fn rejects_unsupported_entries_and_signature_mismatch() {
        let (img, _, _) = synthesize_rgba_image(2, 2, 9);
        let png = encode_image(&img, ImageFormat::Png);

        let txt_entry = [ArchivePageInput {
            path: "readme.txt",
            bytes: b"hello",
        }];
        assert!(matches!(
            validate_illustrated_pages(&txt_entry, 1).unwrap_err(),
            IllustratedPageError::UnsupportedEntry { .. }
        ));

        let spoofed_ext = [ArchivePageInput {
            path: "1.jpg",
            bytes: &png,
        }];
        assert!(matches!(
            validate_illustrated_pages(&spoofed_ext, 1).unwrap_err(),
            IllustratedPageError::UnsupportedEntry { .. }
        ));
    }

    #[test]
    fn rejects_missing_declared_page() {
        let (img, _, _) = synthesize_rgba_image(2, 2, 3);
        let png = encode_image(&img, ImageFormat::Png);

        let entries = [ArchivePageInput {
            path: "1.png",
            bytes: &png,
        }];
        let err = validate_illustrated_pages(&entries, 2).unwrap_err();
        assert_eq!(
            err,
            IllustratedPageError::InvalidPageCount {
                expected: 2,
                actual: 1
            }
        );

        let empty: [ArchivePageInput<'_>; 0] = [];
        let err_zero = validate_illustrated_pages(&empty, 0).unwrap_err();
        assert_eq!(
            err_zero,
            IllustratedPageError::InvalidPageCount {
                expected: 0,
                actual: 0
            }
        );
    }

    #[test]
    fn rejects_truncated_png_and_corrupt_crc() {
        let (img, _, _) = synthesize_rgba_image(8, 8, 12);
        let png = encode_image(&img, ImageFormat::Png);

        // Truncated PNG payload.
        let truncated = &png[..png.len() / 2];
        let err_trunc = validate_illustrated_pages(
            &[ArchivePageInput {
                path: "1.png",
                bytes: truncated,
            }],
            1,
        )
        .unwrap_err();
        assert!(matches!(
            err_trunc,
            IllustratedPageError::DecodeFailed { .. }
        ));

        // Corrupt the trailing IDAT chunk CRC (immediately before the 12-byte IEND chunk).
        let mut corrupt = png.clone();
        let idat_crc_last = corrupt.len() - 13;
        corrupt[idat_crc_last] ^= 0xFF;
        let err_crc = validate_illustrated_pages(
            &[ArchivePageInput {
                path: "1.png",
                bytes: &corrupt,
            }],
            1,
        )
        .unwrap_err();
        assert!(matches!(err_crc, IllustratedPageError::DecodeFailed { .. }));
    }

    #[test]
    fn rejects_resource_abuse_via_budgets() {
        let (img, _, _) = synthesize_rgba_image(10, 10, 22);
        let png = encode_image(&img, ImageFormat::Png);

        let tight_dims = PageValidationBudgets {
            max_width: 8,
            ..PageValidationBudgets::DEFAULT
        };
        let err_dim = validate_illustrated_pages_with_budgets(
            &[ArchivePageInput {
                path: "1.png",
                bytes: &png,
            }],
            1,
            tight_dims,
        )
        .unwrap_err();
        assert!(matches!(
            err_dim,
            IllustratedPageError::BudgetExceeded { .. }
        ));

        let tight_pixels = PageValidationBudgets {
            max_pixels_per_page: 50,
            ..PageValidationBudgets::DEFAULT
        };
        let err_px = validate_illustrated_pages_with_budgets(
            &[ArchivePageInput {
                path: "1.png",
                bytes: &png,
            }],
            1,
            tight_pixels,
        )
        .unwrap_err();
        assert!(matches!(
            err_px,
            IllustratedPageError::BudgetExceeded { .. }
        ));

        let tight_rgba_total = PageValidationBudgets {
            max_total_decoded_rgba_bytes: 600,
            ..PageValidationBudgets::DEFAULT
        };
        // Two 10x10 pages = 800 RGBA bytes > 600.
        let err_total = validate_illustrated_pages_with_budgets(
            &[
                ArchivePageInput {
                    path: "1.png",
                    bytes: &png,
                },
                ArchivePageInput {
                    path: "2.png",
                    bytes: &png,
                },
            ],
            2,
            tight_rgba_total,
        )
        .unwrap_err();
        assert!(matches!(
            err_total,
            IllustratedPageError::BudgetExceeded { .. }
        ));

        let tight_encoded = PageValidationBudgets {
            max_encoded_bytes_per_page: 16,
            ..PageValidationBudgets::DEFAULT
        };
        let err_enc = validate_illustrated_pages_with_budgets(
            &[ArchivePageInput {
                path: "1.png",
                bytes: &png,
            }],
            1,
            tight_encoded,
        )
        .unwrap_err();
        assert!(matches!(
            err_enc,
            IllustratedPageError::BudgetExceeded { .. }
        ));
    }

    fn write_staged_file(root: &Path, rel: &str, bytes: &[u8]) {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(dest, bytes).unwrap();
    }

    #[test]
    fn validates_illustrated_pages_from_private_staging_root() {
        let dir = tempfile::tempdir().unwrap();
        let (img1, raw1, digest1) = synthesize_rgba_image(4, 3, 10);
        let (img2, raw2, digest2) = synthesize_rgba_image(5, 4, 40);
        let (img10, _, _) = synthesize_rgba_image(6, 5, 90);

        let png1 = encode_image(&img1, ImageFormat::Png);
        let webp2 = encode_image(&img2, ImageFormat::WebP);
        let jpeg10 = encode_image(&img10, ImageFormat::Jpeg);

        write_staged_file(dir.path(), "ch1/10.jpg", &jpeg10);
        write_staged_file(dir.path(), "ch1/2.webp", &webp2);
        write_staged_file(dir.path(), "ch1/1.png", &png1);

        let manifest = ["ch1/10.jpg", "ch1/2.webp", "ch1/1.png"];
        let volume = validate_illustrated_staging_root(dir.path(), &manifest, 3)
            .expect("staged illustrated volume should pass");

        let paths: Vec<&str> = volume
            .pages
            .iter()
            .map(|p| p.normalized_path.as_str())
            .collect();
        assert_eq!(paths, vec!["ch1/1.png", "ch1/2.webp", "ch1/10.jpg"]);
        assert_eq!(volume.pages[0].decoded_rgba_bytes, raw1.len());
        assert_eq!(volume.pages[0].rgba_sha256, digest1);
        assert_eq!(volume.pages[1].decoded_rgba_bytes, raw2.len());
        assert_eq!(volume.pages[1].rgba_sha256, digest2);
    }

    #[test]
    fn rejects_staged_symlinks_aliases_excessive_depth_and_truncated_or_unsupported_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (img, _, _) = synthesize_rgba_image(6, 6, 15);
        let png = encode_image(&img, ImageFormat::Png);

        write_staged_file(dir.path(), "ch1/1.png", &png);
        write_staged_file(dir.path(), "ch1/2.png", &png);

        // Case-folded alias in manifest.
        assert!(matches!(
            validate_illustrated_staging_root(dir.path(), &["ch1/1.png", "ch1/1.PNG"], 2),
            Err(IllustratedPageError::DuplicateNormalizedPath { .. })
        ));

        // Backslash and excessive depth (> 16 segments) in manifest.
        assert!(matches!(
            validate_illustrated_staging_root(dir.path(), &["ch1\\1.png"], 1),
            Err(IllustratedPageError::UnsafePath { .. })
        ));
        assert!(matches!(
            validate_illustrated_staging_root(
                dir.path(),
                &["a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/1.png"],
                1
            ),
            Err(IllustratedPageError::UnsafePath { .. })
        ));

        // Truncated PNG bytes on disk fail closed.
        write_staged_file(dir.path(), "ch1/trunc.png", &png[..png.len() / 2]);
        assert!(matches!(
            validate_illustrated_staging_root(dir.path(), &["ch1/trunc.png"], 1),
            Err(IllustratedPageError::DecodeFailed { .. })
        ));

        // Unsupported format or mismatched extension fails closed.
        write_staged_file(dir.path(), "ch1/1.cbz", b"PK\x03\x04dummy");
        assert!(matches!(
            validate_illustrated_staging_root(dir.path(), &["ch1/1.cbz"], 1),
            Err(IllustratedPageError::UnsupportedEntry { .. })
        ));
        write_staged_file(dir.path(), "ch1/spoof.jpg", &png);
        assert!(matches!(
            validate_illustrated_staging_root(dir.path(), &["ch1/spoof.jpg"], 1),
            Err(IllustratedPageError::UnsupportedEntry { .. })
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs as unix_fs;

            // Leaf symlink rejected.
            let leaf = dir.path().join("ch1/2.png");
            fs::remove_file(&leaf).unwrap();
            unix_fs::symlink(dir.path().join("ch1/1.png"), &leaf).unwrap();
            assert!(matches!(
                validate_illustrated_staging_root(dir.path(), &["ch1/1.png", "ch1/2.png"], 2),
                Err(IllustratedPageError::StagingIo { .. })
            ));
            fs::remove_file(&leaf).unwrap();

            // Hardlink alias rejected.
            fs::hard_link(dir.path().join("ch1/1.png"), &leaf).unwrap();
            assert!(matches!(
                validate_illustrated_staging_root(dir.path(), &["ch1/1.png", "ch1/2.png"], 2),
                Err(IllustratedPageError::StagingIo { .. })
            ));
            fs::remove_file(&leaf).unwrap();
            fs::write(&leaf, &png).unwrap();

            // Intermediate directory symlink rejected.
            let ch_dir = dir.path().join("ch1");
            let real_dir = dir.path().join("real_ch1");
            fs::rename(&ch_dir, &real_dir).unwrap();
            unix_fs::symlink(&real_dir, &ch_dir).unwrap();
            assert!(matches!(
                validate_illustrated_staging_root(dir.path(), &["ch1/1.png"], 1),
                Err(IllustratedPageError::StagingIo { .. })
            ));
            fs::remove_file(&ch_dir).unwrap();
            fs::rename(&real_dir, &ch_dir).unwrap();

            // Symlinked staging root rejected.
            let sym_root = dir.path().join("sym_root");
            unix_fs::symlink(dir.path(), &sym_root).unwrap();
            assert!(matches!(
                validate_illustrated_staging_root(&sym_root, &["ch1/1.png"], 1),
                Err(IllustratedPageError::StagingIo { .. })
            ));
        }
    }

    #[test]
    fn comic_info_page_count_accepts_valid_metadata_and_ignores_harmless_fields() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ComicInfo xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <Title>Tom &amp; Jerry</Title>
  <Series>Sample Series</Series>
  <PageCount>2</PageCount>
  <Pages>
    <Page Image="0" ImageWidth="4" ImageHeight="4"/>
    <Page Image="1" ImageWidth="4" ImageHeight="4"/>
  </Pages>
</ComicInfo>"#;

        let count = comic_info_page_count(xml).expect("valid ComicInfo.xml should parse");
        assert_eq!(count, 2);

        let (img1, _, _) = synthesize_rgba_image(4, 4, 1);
        let (img2, _, _) = synthesize_rgba_image(4, 4, 2);
        let png1 = encode_image(&img1, ImageFormat::Png);
        let png2 = encode_image(&img2, ImageFormat::Png);
        let entries = [
            ArchivePageInput {
                path: "1.png",
                bytes: &png1,
            },
            ArchivePageInput {
                path: "2.png",
                bytes: &png2,
            },
        ];
        let volume = validate_illustrated_pages(&entries, count)
            .expect("page validator should accept matching ComicInfo.xml count");
        assert_eq!(volume.declared_page_count, 2);
        assert_eq!(volume.pages.len(), 2);
    }

    #[test]
    fn comic_info_page_count_mismatch_fails_in_page_validator() {
        let xml = br#"<ComicInfo><Title>Wrong Count</Title><PageCount>3</PageCount></ComicInfo>"#;
        let count = comic_info_page_count(xml).expect("valid XML count should parse");
        assert_eq!(count, 3);

        let (img, _, _) = synthesize_rgba_image(2, 2, 11);
        let png = encode_image(&img, ImageFormat::Png);
        let entries = [ArchivePageInput {
            path: "1.png",
            bytes: &png,
        }];

        let err = validate_illustrated_pages(&entries, count).unwrap_err();
        assert_eq!(
            err,
            IllustratedPageError::InvalidPageCount {
                expected: 3,
                actual: 1,
            }
        );
    }

    #[test]
    fn comic_info_page_count_rejects_malformed_and_hidden_nested_text() {
        for bad in [
            b"".as_slice(),
            b"\xFF\xFE<ComicInfo><PageCount>1</PageCount></ComicInfo>".as_slice(),
            b"<ComicInfo><PageCount>1</PageCount>".as_slice(),
            b"<ComicInfo><PageCount>1</Other></ComicInfo>".as_slice(),
            b"<OtherRoot><PageCount>1</PageCount></OtherRoot>".as_slice(),
            b"<ComicInfo><PageCount>1</PageCount></ComicInfo><ComicInfo/>".as_slice(),
            b"<ComicInfo>hidden<PageCount>1</PageCount></ComicInfo>".as_slice(),
            b"<ComicInfo><Pages><Page>hidden</Page></Pages><PageCount>1</PageCount></ComicInfo>"
                .as_slice(),
            b"<ComicInfo><Title>a<Sub>b</Sub></Title><PageCount>1</PageCount></ComicInfo>"
                .as_slice(),
            b"<ComicInfo><Pages><PageCount>1</PageCount></Pages></ComicInfo>".as_slice(),
            b"<ComicInfo><PageCount>1<!--split-->2</PageCount></ComicInfo>".as_slice(),
            b"<ComicInfo><PageCount>1<Child/></PageCount></ComicInfo>".as_slice(),
            b"<ComicInfo><PageCount><![CDATA[1]]></PageCount></ComicInfo>".as_slice(),
        ] {
            let err = comic_info_page_count(bad).unwrap_err();
            assert!(
                matches!(err, IllustratedPageError::DecodeFailed { .. }),
                "expected DecodeFailed for {:?}, got {err:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn comic_info_page_count_rejects_missing_or_empty_page_count() {
        for missing in [
            b"<ComicInfo><Title>No Count</Title></ComicInfo>".as_slice(),
            b"<ComicInfo/>".as_slice(),
            b"<ComicInfo><PageCount/></ComicInfo>".as_slice(),
            b"<ComicInfo><PageCount>   </PageCount></ComicInfo>".as_slice(),
        ] {
            let err = comic_info_page_count(missing).unwrap_err();
            assert!(
                matches!(err, IllustratedPageError::DecodeFailed { .. }),
                "expected DecodeFailed for missing/empty PageCount, got {err:?}"
            );
        }
    }

    #[test]
    fn comic_info_page_count_rejects_duplicate_page_count() {
        let dup = b"<ComicInfo><PageCount>2</PageCount><PageCount>2</PageCount></ComicInfo>";
        let err = comic_info_page_count(dup).unwrap_err();
        assert!(matches!(err, IllustratedPageError::DecodeFailed { .. }));
    }

    #[test]
    fn comic_info_page_count_rejects_zero_overflow_and_oversize_inputs() {
        assert_eq!(
            comic_info_page_count(b"<ComicInfo><PageCount>0</PageCount></ComicInfo>").unwrap_err(),
            IllustratedPageError::InvalidPageCount {
                expected: 0,
                actual: 0,
            }
        );

        let over_max = format!(
            "<ComicInfo><PageCount>{}</PageCount></ComicInfo>",
            DEFAULT_MAX_PAGES + 1
        );
        assert!(matches!(
            comic_info_page_count(over_max.as_bytes()).unwrap_err(),
            IllustratedPageError::BudgetExceeded { .. }
        ));

        let int_overflow =
            b"<ComicInfo><PageCount>99999999999999999999999999999</PageCount></ComicInfo>";
        assert!(matches!(
            comic_info_page_count(int_overflow).unwrap_err(),
            IllustratedPageError::BudgetExceeded { .. }
        ));

        for non_digit in [
            b"<ComicInfo><PageCount>+2</PageCount></ComicInfo>".as_slice(),
            b"<ComicInfo><PageCount>-1</PageCount></ComicInfo>".as_slice(),
            b"<ComicInfo><PageCount>abc</PageCount></ComicInfo>".as_slice(),
        ] {
            assert!(matches!(
                comic_info_page_count(non_digit).unwrap_err(),
                IllustratedPageError::DecodeFailed { .. }
            ));
        }

        let too_large = vec![b' '; MAX_COMIC_INFO_BYTES + 1];
        assert!(matches!(
            comic_info_page_count(&too_large).unwrap_err(),
            IllustratedPageError::BudgetExceeded { .. }
        ));

        let open_tags = "<a>".repeat(MAX_COMIC_INFO_XML_DEPTH + 1);
        let close_tags = "</a>".repeat(MAX_COMIC_INFO_XML_DEPTH + 1);
        let too_deep =
            format!("<ComicInfo>{open_tags}{close_tags}<PageCount>1</PageCount></ComicInfo>");
        assert!(matches!(
            comic_info_page_count(too_deep.as_bytes()).unwrap_err(),
            IllustratedPageError::BudgetExceeded { .. }
        ));
    }

    #[test]
    fn comic_info_page_count_rejects_dtd_entities_and_processing_instructions() {
        for unsafe_xml in [
            br#"<!DOCTYPE ComicInfo [ <!ENTITY xxe "2"> ]><ComicInfo><PageCount>&xxe;</PageCount></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Title>&custom;</Title><PageCount>2</PageCount></ComicInfo>"#.as_slice(),
            br#"<?xml-stylesheet type="text/xsl" href="evil.xsl"?><ComicInfo><PageCount>2</PageCount></ComicInfo>"#.as_slice(),
        ] {
            let err = comic_info_page_count(unsafe_xml).unwrap_err();
            assert!(
                matches!(err, IllustratedPageError::DecodeFailed { .. }),
                "expected DecodeFailed for unsafe XML, got {err:?}"
            );
        }
    }

    #[test]
    fn comic_info_identity_extracts_trimmed_direct_fields_and_predefined_escapes_without_page_count(
    ) {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ComicInfo xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <Title>Ignored &amp; Title</Title>
  <Series>  Tom &amp; Jerry &lt;Vol&gt; &quot;Special&quot; &apos;&#65;&apos;  </Series>
  <Number> 12.5 </Number>
  <Volume>  2  </Volume>
  <LanguageISO> en-US </LanguageISO>
  <Pages>
    <Page Image="0" ImageWidth="4" ImageHeight="4"/>
  </Pages>
</ComicInfo>"#;

        let identity = comic_info_identity(xml)
            .expect("valid ComicInfo.xml without PageCount should parse")
            .expect("identity metadata should be present");
        assert_eq!(
            identity,
            ComicInfoIdentity {
                series: Some("Tom & Jerry <Vol> \"Special\" 'A'".to_string()),
                number: Some("12.5".to_string()),
                volume: Some("2".to_string()),
                language_iso: Some("en-US".to_string()),
            }
        );

        let partial = br#"<ComicInfo><Series>Solo Leveling</Series><Number>1</Number></ComicInfo>"#;
        let partial_id = comic_info_identity(partial)
            .expect("partial ComicInfo.xml should parse")
            .expect("partial identity should be Some");
        assert_eq!(
            partial_id,
            ComicInfoIdentity {
                series: Some("Solo Leveling".to_string()),
                number: Some("1".to_string()),
                volume: None,
                language_iso: None,
            }
        );
    }

    #[test]
    fn comic_info_identity_returns_none_when_no_identity_metadata_present() {
        for xml in [
            br#"<ComicInfo><Title>Only Title</Title><PageCount>2</PageCount></ComicInfo>"#
                .as_slice(),
            br#"<ComicInfo/>"#.as_slice(),
            br#"<ComicInfo><Pages><Page Image="0"/></Pages></ComicInfo>"#.as_slice(),
        ] {
            let identity = comic_info_identity(xml).expect("valid XML without identity should ok");
            assert_eq!(identity, None);
        }
    }

    #[test]
    fn comic_info_identity_enforces_page_count_semantics_when_present() {
        assert_eq!(
            comic_info_identity(
                br#"<ComicInfo><Series>Valid</Series><PageCount>0</PageCount></ComicInfo>"#,
            )
            .unwrap_err(),
            IllustratedPageError::InvalidPageCount {
                expected: 0,
                actual: 0,
            }
        );

        for bad_count in [
            br#"<ComicInfo><Series>Valid</Series><PageCount>abc</PageCount></ComicInfo>"#
                .as_slice(),
            br#"<ComicInfo><Series>Valid</Series><PageCount>2</PageCount><PageCount>2</PageCount></ComicInfo>"#
                .as_slice(),
            br#"<ComicInfo><Series>Valid</Series><PageCount/></ComicInfo>"#.as_slice(),
        ] {
            assert!(matches!(
                comic_info_identity(bad_count).unwrap_err(),
                IllustratedPageError::DecodeFailed { .. }
            ));
        }
    }

    #[test]
    fn comic_info_identity_rejects_nested_duplicate_empty_and_ambiguous_spoof() {
        for empty_ok in [
            br#"<ComicInfo><Series/></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Number/></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Volume/></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><LanguageISO/></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Series>   </Series></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Series> &#x20; </Series></ComicInfo>"#.as_slice(),
        ] {
            assert_eq!(
                comic_info_identity(empty_ok).unwrap(),
                None,
                "expected Ok(None) for empty identity tag {:?}",
                String::from_utf8_lossy(empty_ok)
            );
        }
        for bad in [
            br#"<ComicInfo><Pages><Series>Spoof</Series></Pages></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Other><Number>1</Number></Other></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Series>A</Series><Series>B</Series></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Series>A</Series><ns:Series>B</ns:Series></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Number>1</Number><Number>2</Number></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Volume>1</Volume><Volume>2</Volume></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><LanguageISO>en</LanguageISO><LanguageISO>ja</LanguageISO></ComicInfo>"#
                .as_slice(),
            br#"<ComicInfo><Series>Foo<B>Bar</B></Series></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Series>Foo<Child/>Bar</Series></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Series>Foo<!--split-->Bar</Series></ComicInfo>"#.as_slice(),
            br#"<ComicInfo><Series><![CDATA[Foo]]></Series></ComicInfo>"#.as_slice(),
            br#"<ComicInfo>spoof<Series>Real</Series></ComicInfo>"#.as_slice(),
        ] {
            let err = comic_info_identity(bad).unwrap_err();
            assert!(
                matches!(err, IllustratedPageError::DecodeFailed { .. }),
                "expected DecodeFailed for {:?}, got {err:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn comic_info_identity_rejects_controls_unsafe_refs_and_oversized_fields_without_raw_values() {
        for bad_ctrl in [
            b"<ComicInfo><Series>SECRET_RAW_1\nLine2</Series></ComicInfo>".as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_2\tTab</Series></ComicInfo>".as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_3\x00Nul</Series></ComicInfo>".as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_4\x1bEsc</Series></ComicInfo>".as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_5\x7fDel</Series></ComicInfo>".as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_6&#0;Ref</Series></ComicInfo>".as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_7&#10;Ref</Series></ComicInfo>".as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_8&#x1F;Ref</Series></ComicInfo>".as_slice(),
            br#"<!DOCTYPE ComicInfo [ <!ENTITY xxe "SECRET_RAW_9"> ]><ComicInfo><Series>&xxe;</Series></ComicInfo>"#.as_slice(),
            b"<ComicInfo><Series>SECRET_RAW_10&custom;</Series></ComicInfo>".as_slice(),
            br#"<?xml-stylesheet type="text/xsl" href="evil.xsl"?><ComicInfo><Series>SECRET_RAW_11</Series></ComicInfo>"#.as_slice(),
        ] {
            let err = comic_info_identity(bad_ctrl).unwrap_err();
            assert!(
                matches!(err, IllustratedPageError::DecodeFailed { .. }),
                "expected DecodeFailed for control/unsafe XML, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                !msg.contains("SECRET_RAW_"),
                "error message must not leak raw field value: {msg}"
            );
        }

        let long_series = format!(
            "<ComicInfo><Series>SECRET_OVER_{}</Series></ComicInfo>",
            "a".repeat(MAX_COMIC_INFO_SERIES_BYTES + 1)
        );
        let err_series = comic_info_identity(long_series.as_bytes()).unwrap_err();
        assert!(matches!(
            err_series,
            IllustratedPageError::BudgetExceeded { .. }
        ));
        assert!(!err_series.to_string().contains("SECRET_OVER_"));

        let long_raw = format!(
            "<ComicInfo><Series>SECRET_RAW_OVER_{}</Series></ComicInfo>",
            "a".repeat(MAX_COMIC_INFO_FIELD_RAW_BYTES + 1)
        );
        let err_raw = comic_info_identity(long_raw.as_bytes()).unwrap_err();
        assert!(matches!(
            err_raw,
            IllustratedPageError::BudgetExceeded { .. }
        ));
        assert!(!err_raw.to_string().contains("SECRET_RAW_OVER_"));

        let long_lang = format!(
            "<ComicInfo><LanguageISO>{}</LanguageISO></ComicInfo>",
            "e".repeat(MAX_COMIC_INFO_LANGUAGE_ISO_BYTES + 1)
        );
        assert!(matches!(
            comic_info_identity(long_lang.as_bytes()).unwrap_err(),
            IllustratedPageError::BudgetExceeded { .. }
        ));

        let too_large = vec![b' '; MAX_COMIC_INFO_BYTES + 1];
        assert!(matches!(
            comic_info_identity(&too_large).unwrap_err(),
            IllustratedPageError::BudgetExceeded { .. }
        ));

        let open_tags = "<a>".repeat(MAX_COMIC_INFO_XML_DEPTH + 1);
        let close_tags = "</a>".repeat(MAX_COMIC_INFO_XML_DEPTH + 1);
        let too_deep = format!("<ComicInfo>{open_tags}{close_tags}</ComicInfo>");
        assert!(matches!(
            comic_info_identity(too_deep.as_bytes()).unwrap_err(),
            IllustratedPageError::BudgetExceeded { .. }
        ));
    }

    #[test]
    fn cbz_page_order_proof_and_cbr_confined_hold_policy_reject_disguised_containers() {
        // 1. Container classification distinguishes native CBZ, confined-hold CBR, and separate PDF.
        assert_eq!(
            classify_illustrated_container(Path::new("issue01.cbz"), b"PK\x03\x04\x14\x00")
                .unwrap(),
            IllustratedContainerDisposition::VerifiedCbzReaderNative
        );
        assert_eq!(
            classify_illustrated_container(Path::new("issue01.cbr"), b"Rar!\x1a\x07\x00extra")
                .unwrap(),
            IllustratedContainerDisposition::ConfinedCbrHold { rar_version: 4 }
        );
        assert_eq!(
            classify_illustrated_container(Path::new("issue01.cbr"), b"Rar!\x1a\x07\x01\x00extra")
                .unwrap(),
            IllustratedContainerDisposition::ConfinedCbrHold { rar_version: 5 }
        );
        assert_eq!(
            classify_illustrated_container(Path::new("volume01.pdf"), b"%PDF-1.7\n").unwrap(),
            IllustratedContainerDisposition::SeparatePdfReaderHold
        );

        // Mismatched extension vs magic bytes fail closed.
        for (name, header) in [
            ("rar-as-cbz.cbz", b"Rar!\x1a\x07\x01\x00".as_slice()),
            ("zip-as-cbr.cbr", b"PK\x03\x04\x14\x00".as_slice()),
            ("pdf-as-cbz.cbz", b"%PDF-1.7\n".as_slice()),
            ("zip-as-pdf.pdf", b"PK\x03\x04\x14\x00".as_slice()),
            ("tar-disguised.tar", b"ustar\x00".as_slice()),
            ("empty.cbz", b"".as_slice()),
        ] {
            assert!(
                matches!(
                    classify_illustrated_container(Path::new(name), header),
                    Err(IllustratedPageError::UnsupportedEntry { .. })
                ),
                "expected container mismatch rejection for {name}"
            );
        }

        // Codec classification explicitly distinguishes verified vs unsupported codecs.
        assert_eq!(
            classify_page_codec("png"),
            IllustratedPageCodecStatus::Verified
        );
        assert_eq!(
            classify_page_codec("JPEG"),
            IllustratedPageCodecStatus::Verified
        );
        assert_eq!(
            classify_page_codec("webp"),
            IllustratedPageCodecStatus::Verified
        );
        assert_eq!(
            classify_page_codec("avif"),
            IllustratedPageCodecStatus::Unsupported
        );
        assert_eq!(
            classify_page_codec("jxl"),
            IllustratedPageCodecStatus::Unsupported
        );

        // 2. CBZ natural reading order (pages 1, 2, 10) with ComicInfo PageCount agreement and
        // deterministic RGBA pixel digests.
        let (img1, _, sha1) = synthesize_rgba_image(4, 4, 10);
        let (img2, _, sha2) = synthesize_rgba_image(4, 4, 20);
        let (img10, _, sha10) = synthesize_rgba_image(4, 4, 30);
        let p1 = encode_image(&img1, ImageFormat::Png);
        let p2 = encode_image(&img2, ImageFormat::Png);
        let p10 = encode_image(&img10, ImageFormat::Png);

        let declared = comic_info_page_count(b"<ComicInfo><PageCount>3</PageCount></ComicInfo>")
            .expect("valid ComicInfo page count");
        assert_eq!(declared, 3);

        let entries = [
            ArchivePageInput {
                path: "ch01/page10.png",
                bytes: &p10,
            },
            ArchivePageInput {
                path: "ch01/page2.png",
                bytes: &p2,
            },
            ArchivePageInput {
                path: "ch01/page1.png",
                bytes: &p1,
            },
        ];
        let validated = validate_illustrated_pages_with_budgets(
            &entries,
            declared,
            PageValidationBudgets::DEFAULT,
        )
        .expect("natural order CBZ pages should validate");
        assert_eq!(validated.pages.len(), 3);
        assert_eq!(validated.pages[0].normalized_path, "ch01/page1.png");
        assert_eq!(validated.pages[0].rgba_sha256, sha1);
        assert_eq!(
            validated.pages[0].format.codec_status(),
            IllustratedPageCodecStatus::Verified
        );
        assert_eq!(validated.pages[1].normalized_path, "ch01/page2.png");
        assert_eq!(validated.pages[1].rgba_sha256, sha2);
        assert_eq!(validated.pages[2].normalized_path, "ch01/page10.png");
        assert_eq!(validated.pages[2].rgba_sha256, sha10);
    }
}
