use crate::{MonarrError, Result};
use serde::{Deserialize, Serialize};

const MAX_PAGES: usize = 2_048;
const MAX_PAGE_WIDTH: u32 = 8_192;
const MAX_PAGE_HEIGHT: u32 = 8_192;
const MAX_PIXELS_PER_PAGE: u64 = 16_777_216;
const MAX_TOTAL_DECODED_RGBA_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_PIXELS: u64 = MAX_TOTAL_DECODED_RGBA_BYTES / 4;

const MAX_COMIC_INFO_SERIES_BYTES: usize = 512;
const MAX_COMIC_INFO_FIELD_BYTES: usize = 64;

/// Validated archive identity proof produced for a reader media file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReaderValidationProof {
    pub source_sha256: String,
    pub pages: Option<Vec<VerifiedReaderPage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comic_info: Option<ComicInfoIdentity>,
}

/// Explicit per-chapter/issue identity metadata extracted from `ComicInfo.xml`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ComicInfoIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_iso: Option<String>,
}

/// Validated identity and dimension metadata for a single CBZ page.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifiedReaderPage {
    pub page_index: u32,
    pub width: u32,
    pub height: u32,
    pub encoded_sha256: String,
    pub rgba_sha256: String,
}

impl ComicInfoIdentity {
    /// Validate that at least one identity field is present and all supplied
    /// fields are non-empty, free of control characters, and within byte bounds.
    pub fn validate(&self) -> Result<()> {
        let fields = [
            (self.series.as_deref(), MAX_COMIC_INFO_SERIES_BYTES),
            (self.number.as_deref(), MAX_COMIC_INFO_FIELD_BYTES),
            (self.volume.as_deref(), MAX_COMIC_INFO_FIELD_BYTES),
            (self.language_iso.as_deref(), MAX_COMIC_INFO_FIELD_BYTES),
        ];

        let mut has_any = false;
        for (value, max_bytes) in fields {
            let Some(text) = value else {
                continue;
            };
            has_any = true;
            validate_comic_info_field(text, max_bytes)?;
        }

        if !has_any {
            return Err(MonarrError::Parse(
                "comic_info identity must specify at least one field".to_string(),
            ));
        }

        Ok(())
    }
}

fn validate_comic_info_field(value: &str, max_bytes: usize) -> Result<()> {
    if value.is_empty() {
        return Err(MonarrError::Parse(
            "comic_info field cannot be empty".to_string(),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "comic_info field cannot contain control characters".to_string(),
        ));
    }
    if value.len() > max_bytes {
        return Err(MonarrError::Policy(
            "comic_info field exceeds maximum byte length".to_string(),
        ));
    }
    Ok(())
}

impl ReaderValidationProof {
    /// Validate digest formatting, page ordering, and CBZ resource bounds.
    pub fn validate(&self) -> Result<()> {
        if !is_lowercase_sha256_hex(&self.source_sha256) {
            return Err(MonarrError::Parse(
                "invalid source sha256 digest".to_string(),
            ));
        }

        let Some(pages) = self.pages.as_ref() else {
            if self.comic_info.is_some() {
                return Err(MonarrError::Policy(
                    "comic_info is only allowed for CBZ proofs with pages".to_string(),
                ));
            }
            return Ok(());
        };

        if let Some(comic_info) = self.comic_info.as_ref() {
            comic_info.validate()?;
        }

        if pages.is_empty() {
            return Err(MonarrError::Parse(
                "reader validation proof pages cannot be empty".to_string(),
            ));
        }

        if pages.len() > MAX_PAGES {
            return Err(MonarrError::Policy(
                "reader validation proof exceeds maximum page count".to_string(),
            ));
        }

        let mut total_pixels: u64 = 0;

        for (idx, page) in pages.iter().enumerate() {
            let expected_index = u32::try_from(idx + 1)
                .map_err(|_| MonarrError::Policy("invalid reader page index".to_string()))?;
            if page.page_index != expected_index {
                return Err(MonarrError::Parse("invalid reader page index".to_string()));
            }

            if page.width == 0
                || page.height == 0
                || page.width > MAX_PAGE_WIDTH
                || page.height > MAX_PAGE_HEIGHT
            {
                return Err(MonarrError::Policy(
                    "invalid reader page dimensions".to_string(),
                ));
            }

            let pixels = u64::from(page.width) * u64::from(page.height);
            if pixels > MAX_PIXELS_PER_PAGE {
                return Err(MonarrError::Policy(
                    "reader page exceeds pixel limit".to_string(),
                ));
            }

            total_pixels = total_pixels
                .checked_add(pixels)
                .filter(|&sum| sum <= MAX_TOTAL_PIXELS)
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "reader validation proof exceeds total pixel limit".to_string(),
                    )
                })?;

            if !is_lowercase_sha256_hex(&page.encoded_sha256) {
                return Err(MonarrError::Parse(
                    "invalid reader page encoded sha256 digest".to_string(),
                ));
            }

            if !is_lowercase_sha256_hex(&page.rgba_sha256) {
                return Err(MonarrError::Parse(
                    "invalid reader page rgba sha256 digest".to_string(),
                ));
            }
        }

        Ok(())
    }
}

fn is_lowercase_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_64(ch: char) -> String {
        std::iter::repeat_n(ch, 64).collect()
    }

    fn sample_page(page_index: u32, width: u32, height: u32) -> VerifiedReaderPage {
        VerifiedReaderPage {
            page_index,
            width,
            height,
            encoded_sha256: hex_64('a'),
            rgba_sha256: hex_64('b'),
        }
    }

    #[test]
    fn valid_source_only_proof_without_pages_succeeds() {
        let proof = ReaderValidationProof {
            source_sha256: hex_64('0'),
            pages: None,
            comic_info: None,
        };
        assert!(proof.validate().is_ok());
    }

    #[test]
    fn valid_cbz_proof_with_pages_succeeds_and_roundtrips_json() {
        let proof = ReaderValidationProof {
            source_sha256: hex_64('f'),
            pages: Some(vec![sample_page(1, 1200, 1800), sample_page(2, 8192, 2048)]),
            comic_info: None,
        };
        assert!(proof.validate().is_ok());

        let json = serde_json::to_value(&proof).unwrap();
        assert!(json.get("comic_info").is_none());
        let decoded: ReaderValidationProof = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, proof);
    }

    #[test]
    fn rejects_empty_some_pages() {
        let proof = ReaderValidationProof {
            source_sha256: hex_64('1'),
            pages: Some(Vec::new()),
            comic_info: None,
        };
        assert!(proof.validate().is_err());
    }

    #[test]
    fn rejects_malformed_sha256_digests() {
        let uppercase = "A".repeat(64);
        let short = "a".repeat(63);
        let non_hex = format!("{}g", "a".repeat(63));

        for bad in [&uppercase, &short, &non_hex] {
            let bad_source = ReaderValidationProof {
                source_sha256: bad.clone(),
                pages: None,
                comic_info: None,
            };
            assert!(bad_source.validate().is_err());

            let mut bad_encoded = sample_page(1, 100, 100);
            bad_encoded.encoded_sha256 = bad.clone();
            let proof_encoded = ReaderValidationProof {
                source_sha256: hex_64('0'),
                pages: Some(vec![bad_encoded]),
                comic_info: None,
            };
            assert!(proof_encoded.validate().is_err());

            let mut bad_rgba = sample_page(1, 100, 100);
            bad_rgba.rgba_sha256 = bad.clone();
            let proof_rgba = ReaderValidationProof {
                source_sha256: hex_64('0'),
                pages: Some(vec![bad_rgba]),
                comic_info: None,
            };
            assert!(proof_rgba.validate().is_err());
        }
    }

    #[test]
    fn rejects_zero_duplicate_gap_misordered_and_over_max_page_indices() {
        let zero_index = ReaderValidationProof {
            source_sha256: hex_64('2'),
            pages: Some(vec![sample_page(0, 10, 10)]),
            comic_info: None,
        };
        assert!(zero_index.validate().is_err());

        let duplicate = ReaderValidationProof {
            source_sha256: hex_64('2'),
            pages: Some(vec![sample_page(1, 10, 10), sample_page(1, 10, 10)]),
            comic_info: None,
        };
        assert!(duplicate.validate().is_err());

        let gap = ReaderValidationProof {
            source_sha256: hex_64('2'),
            pages: Some(vec![sample_page(1, 10, 10), sample_page(3, 10, 10)]),
            comic_info: None,
        };
        assert!(gap.validate().is_err());

        let misordered = ReaderValidationProof {
            source_sha256: hex_64('2'),
            pages: Some(vec![sample_page(2, 10, 10), sample_page(1, 10, 10)]),
            comic_info: None,
        };
        assert!(misordered.validate().is_err());

        let too_many_pages: Vec<VerifiedReaderPage> =
            (1..=2049).map(|idx| sample_page(idx, 1, 1)).collect();
        let over_max_pages = ReaderValidationProof {
            source_sha256: hex_64('2'),
            pages: Some(too_many_pages),
            comic_info: None,
        };
        assert!(over_max_pages.validate().is_err());
    }

    #[test]
    fn rejects_out_of_bounds_dimensions_per_page_and_total_pixel_limits() {
        let zero_width = ReaderValidationProof {
            source_sha256: hex_64('3'),
            pages: Some(vec![sample_page(1, 0, 100)]),
            comic_info: None,
        };
        assert!(zero_width.validate().is_err());

        let zero_height = ReaderValidationProof {
            source_sha256: hex_64('3'),
            pages: Some(vec![sample_page(1, 100, 0)]),
            comic_info: None,
        };
        assert!(zero_height.validate().is_err());

        let over_width = ReaderValidationProof {
            source_sha256: hex_64('3'),
            pages: Some(vec![sample_page(1, 8_193, 100)]),
            comic_info: None,
        };
        assert!(over_width.validate().is_err());

        let over_height = ReaderValidationProof {
            source_sha256: hex_64('3'),
            pages: Some(vec![sample_page(1, 100, 8_193)]),
            comic_info: None,
        };
        assert!(over_height.validate().is_err());

        let over_page_pixels = ReaderValidationProof {
            source_sha256: hex_64('3'),
            pages: Some(vec![sample_page(1, 4_097, 4_096)]),
            comic_info: None,
        };
        assert!(over_page_pixels.validate().is_err());

        // 4 pages * 16_777_216 pixels = 67_108_864 pixels (256 MiB RGBA) -> exact max allowed.
        let at_total_limit = ReaderValidationProof {
            source_sha256: hex_64('3'),
            pages: Some(vec![
                sample_page(1, 4_096, 4_096),
                sample_page(2, 4_096, 4_096),
                sample_page(3, 4_096, 4_096),
                sample_page(4, 4_096, 4_096),
            ]),
            comic_info: None,
        };
        assert!(at_total_limit.validate().is_ok());

        // Adding 1 more pixel exceeds 256 MiB RGBA total pixel limit.
        let over_total_limit = ReaderValidationProof {
            source_sha256: hex_64('3'),
            pages: Some(vec![
                sample_page(1, 4_096, 4_096),
                sample_page(2, 4_096, 4_096),
                sample_page(3, 4_096, 4_096),
                sample_page(4, 4_096, 4_096),
                sample_page(5, 1, 1),
            ]),
            comic_info: None,
        };
        assert!(over_total_limit.validate().is_err());
    }

    #[test]
    fn comic_info_json_backwards_compatibility_and_roundtrip() {
        let legacy_json = serde_json::json!({
            "source_sha256": hex_64('4'),
            "pages": null
        });
        let decoded: ReaderValidationProof = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(
            decoded,
            ReaderValidationProof {
                source_sha256: hex_64('4'),
                pages: None,
                comic_info: None,
            }
        );

        let serialized_without_comic_info = serde_json::to_value(&decoded).unwrap();
        assert!(serialized_without_comic_info.get("comic_info").is_none());

        let with_identity = ReaderValidationProof {
            source_sha256: hex_64('5'),
            pages: Some(vec![sample_page(1, 100, 200)]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Series".to_string()),
                number: Some("12".to_string()),
                volume: None,
                language_iso: Some("en".to_string()),
            }),
        };
        assert!(with_identity.validate().is_ok());

        let json = serde_json::to_value(&with_identity).unwrap();
        let ci_obj = json.get("comic_info").unwrap().as_object().unwrap();
        assert!(!ci_obj.contains_key("volume"));
        let roundtripped: ReaderValidationProof = serde_json::from_value(json).unwrap();
        assert_eq!(roundtripped, with_identity);
    }

    #[test]
    fn rejects_malformed_comic_info_identity_and_non_cbz_usage() {
        // All-None identity is invalid.
        let empty_identity = ComicInfoIdentity {
            series: None,
            number: None,
            volume: None,
            language_iso: None,
        };
        assert!(empty_identity.validate().is_err());

        // Unknown fields are rejected on deserialization.
        let unknown_field = serde_json::json!({
            "series": "Valid",
            "title": "Untrusted"
        });
        assert!(serde_json::from_value::<ComicInfoIdentity>(unknown_field).is_err());

        // Empty strings, control characters, and over-limit lengths are rejected without echoing metadata.
        let control_secret = "Secret\nTitle";
        let malformed_cases = [
            ComicInfoIdentity {
                series: Some(String::new()),
                number: None,
                volume: None,
                language_iso: None,
            },
            ComicInfoIdentity {
                series: Some("Valid".to_string()),
                number: Some(String::new()),
                volume: None,
                language_iso: None,
            },
            ComicInfoIdentity {
                series: Some(control_secret.to_string()),
                number: None,
                volume: None,
                language_iso: None,
            },
            ComicInfoIdentity {
                series: None,
                number: Some("1\t2".to_string()),
                volume: None,
                language_iso: None,
            },
            ComicInfoIdentity {
                series: Some("s".repeat(MAX_COMIC_INFO_SERIES_BYTES + 1)),
                number: None,
                volume: None,
                language_iso: None,
            },
            ComicInfoIdentity {
                series: None,
                number: Some("n".repeat(MAX_COMIC_INFO_FIELD_BYTES + 1)),
                volume: None,
                language_iso: None,
            },
            ComicInfoIdentity {
                series: None,
                number: None,
                volume: Some("v".repeat(MAX_COMIC_INFO_FIELD_BYTES + 1)),
                language_iso: None,
            },
            ComicInfoIdentity {
                series: None,
                number: None,
                volume: None,
                language_iso: Some("l".repeat(MAX_COMIC_INFO_FIELD_BYTES + 1)),
            },
        ];
        for bad in malformed_cases {
            let err = bad.validate().unwrap_err();
            let msg = err.to_string();
            assert!(!msg.contains("Secret"));
            assert!(!msg.contains("Title"));

            let proof = ReaderValidationProof {
                source_sha256: hex_64('6'),
                pages: Some(vec![sample_page(1, 100, 100)]),
                comic_info: Some(bad),
            };
            assert!(proof.validate().is_err());
        }

        // Exact boundary lengths are accepted.
        let at_limit = ComicInfoIdentity {
            series: Some("s".repeat(MAX_COMIC_INFO_SERIES_BYTES)),
            number: Some("n".repeat(MAX_COMIC_INFO_FIELD_BYTES)),
            volume: Some("v".repeat(MAX_COMIC_INFO_FIELD_BYTES)),
            language_iso: Some("l".repeat(MAX_COMIC_INFO_FIELD_BYTES)),
        };
        assert!(at_limit.validate().is_ok());

        // Valid comic_info is rejected when pages is None (non-CBZ proof).
        let non_cbz_with_comic_info = ReaderValidationProof {
            source_sha256: hex_64('7'),
            pages: None,
            comic_info: Some(at_limit),
        };
        assert!(non_cbz_with_comic_info.validate().is_err());
    }
}
