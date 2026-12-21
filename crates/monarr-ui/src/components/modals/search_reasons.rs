use crate::api::{arr_field, s_field};
use crate::json_lite::Value;

fn label(code: &str, message: &str) -> String {
    let text = match code {
        "custom_format_score_not_improved" => "No improvement in custom format score",
        "better_quality_exists" => "Existing file has higher quality",
        "better_revision_exists" => "Existing file has a better revision",
        "custom_format_minimum_score" => "Custom format score below minimum",
        "min_custom_format_upgrade_not_met" => "Custom format score gain too small",
        "custom_format_cutoff_met" => "Custom format score cutoff already met",
        "quality_cutoff_met" => "Quality cutoff already met",
        "upgrades_not_allowed" => "Upgrades disabled",
        "quality_not_wanted" => "Quality outside profile",
        "language_not_wanted" => "Language outside profile",
        "must_contain_missing" => "Required term missing",
        "must_not_contain_present" => "Contains an excluded term",
        "minimum_seeders" => "Too few seeders",
        "minimum_age_delay" => "Waiting for a better release",
        "already_in_queue" => "Another release is already queued",
        "title_mismatch" => "Title does not match",
        "below_minimum_size" => "File below minimum size",
        "above_maximum_size" => "File above maximum size",
        _ if !message.is_empty() => message,
        _ => code,
    };
    // Keep prose (including file names) intact. Future rule keys still read as text.
    if text.contains(' ') {
        return text.to_owned();
    }
    let mut words = text.replace('_', " ");
    if let Some(first) = words.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    words
}

/// The scorer may report the same rule for multiple files or queue entries.
/// Count occurrences, not episodes, and keep the scorer's order of first appearance.
pub(super) fn reasons(row: &Value) -> Vec<String> {
    let mut groups: Vec<(&str, &str, usize)> = Vec::new();
    for entry in arr_field(row, &["rejections"]) {
        let message = s_field(entry, &["message"]).trim();
        let code = entry
            .as_str()
            .unwrap_or_else(|| s_field(entry, &["reason"]))
            .trim();
        let key = if code.is_empty() { message } else { code };
        if key.is_empty() {
            continue;
        }
        if let Some((_, detail, count)) = groups.iter_mut().find(|(k, _, _)| *k == key) {
            // A message specific to one file may misrepresent the entire group.
            if *detail != message {
                *detail = "";
            }
            *count += 1;
        } else {
            groups.push((key, message, 1));
        }
    }
    groups
        .into_iter()
        .map(|(key, message, count)| {
            let mut text = label(key, message);
            if count > 1 {
                text.push_str(" ×");
                crate::json_lite::push_u64(&mut text, count as u64);
            }
            text
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::reasons;
    use crate::json_lite::json;

    #[test]
    fn groups_pack_rejections_by_rule_even_when_file_scores_differ() {
        let row = json!({"rejections": [
            {"reason": "custom_format_score_not_improved", "message": "Existing score 7000"},
            "better_quality_exists",
            {"reason": "custom_format_score_not_improved", "message": "Existing score 8000"},
            "custom_format_score_not_improved"
        ]});
        assert_eq!(
            reasons(&row),
            [
                "No improvement in custom format score ×3",
                "Existing file has higher quality"
            ]
        );
    }

    #[test]
    fn handles_new_rules_and_message_only_rejections() {
        let row = json!({"rejections": [
            {"reason": "new_rule", "message": "Missing track_03"},
            {"reason": "  ", "message": "No match"},
            " No match ",
            "other_rule",
            null,
            {}
        ]});
        assert_eq!(
            reasons(&row),
            ["Missing track_03", "No match ×2", "Other rule"]
        );
    }
}
