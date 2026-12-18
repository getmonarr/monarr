use super::dom::{empty, icon, span_kids_title, span_t, IconKind};
use crate::json_lite::Value;
use leptos::prelude::AnyView;

const LABEL: &str = "✓ Monarr Verified";

/// The file result must come from the file itself. Missing, malformed or
/// conflicting API representations cannot supply a positive result.
pub fn flag(row: &Value) -> Option<bool> {
    match (row.get("monarr_verified"), row.get("monarrVerified")) {
        (Some(value), None) | (None, Some(value)) => value.as_bool(),
        (Some(a), Some(b)) if a == b => a.as_bool(),
        _ => None,
    }
}

pub fn is_tag(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case(LABEL)
}

pub fn tagged(row: &Value) -> bool {
    ["tags", "labels"].iter().any(|field| {
        row.get(*field)
            .and_then(Value::as_array)
            .is_some_and(|tags| tags.iter().filter_map(Value::as_str).any(is_tag))
    })
}

#[inline(never)]
fn badge() -> AnyView {
    const DESCRIPTION: &str = "Monarr Verified · File matches its recorded checksum";
    span_kids_title(
        "monarr-verified",
        DESCRIPTION.into(),
        vec![
            icon(IconKind::Verified, 18),
            span_t("sr-only", DESCRIPTION.into()),
        ],
    )
}

pub fn file_badge(row: &Value) -> AnyView {
    if flag(row) == Some(true) {
        badge()
    } else {
        empty()
    }
}

/// An external tag may have gone stale. Only the live status gets a green shield.
pub fn item_badge(result: Option<bool>, has_tag: bool) -> Option<AnyView> {
    match result {
        Some(true) => Some(badge()),
        None if has_tag => Some(span_kids_title(
            "muted",
            "External verification label · Open the files to check current status".into(),
            vec![
                icon(IconKind::Info, 15),
                span_t("sr-only", "External label only".into()),
            ],
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_lite::json;

    #[test]
    fn file_result_requires_an_explicit_consistent_boolean() {
        assert_eq!(flag(&json!({"monarr_verified": true})), Some(true));
        assert_eq!(flag(&json!({"monarrVerified": false})), Some(false));
        for row in [
            json!({"monarr_verified": "true"}),
            json!({"monarrVerified": 1}),
            json!({"monarr_verified": null}),
            json!({"monarr_verified": false, "monarrVerified": true}),
            json!({"verified": true, "progress": 1, "sha256": "present", "safe_to_delete_file": true}),
        ] {
            assert_eq!(flag(&row), None);
        }
    }

    #[test]
    fn external_labels_never_supply_file_evidence() {
        let row = json!({"tags": ["✓ Monarr Verified"], "files": [{"path": "part.mkv"}]});
        assert!(tagged(&row));
        assert_eq!(flag(&row), None);
        assert_eq!(
            flag(&row.get("files").unwrap().as_array().unwrap()[0]),
            None
        );
        assert!(tagged(&json!({"labels": ["✓ monarr verified"]})));
        assert!(!tagged(&json!({"tags": ["✓ Monarr Verified copy"]})));
        assert_eq!(
            flag(&json!({"labels": ["✓ Monarr Verified"], "monarr_verified": false})),
            Some(false)
        );
    }
}
