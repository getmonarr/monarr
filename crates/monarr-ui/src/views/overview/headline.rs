//! Home's first line answers the question people open it with.
use super::*;
use crate::shell::nav::Queue;

fn spoken(n: usize) -> String {
    const WORDS: [&str; 10] = [
        "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten",
    ];
    n.checked_sub(1)
        .and_then(|i| WORDS.get(i))
        .map_or_else(|| count(n as u64), |word| (*word).to_string())
}

pub(super) fn needs_sentence(n: usize) -> String {
    match n {
        0 => "Nothing needs you.".into(),
        1 => "One thing needs you.".into(),
        n => format!("{} things need you.", spoken(n)),
    }
}

/// The text before the title, the title, and the text after it.
fn next_sentence(report: &Value) -> Option<(&'static str, String, String)> {
    let first = arr_field(report, &["arriving"]).first()?;
    let eta = i_field(first, &["eta_secs"]);
    if eta > 0 {
        let left = crate::api::fmt_duration(eta);
        return Some(("Next ready: ", frames::title(first), format!(" in {left}.")));
    }
    let coming = i_field(report, &["arriving_total"]).max(1) as usize;
    let verb = if coming == 1 { "is" } else { "are" };
    Some((
        "",
        String::new(),
        format!("{} {verb} on the way.", spoken(coming)),
    ))
}

pub(super) fn view(app: AppState, queue: Queue) -> AnyView {
    let body = move || {
        let report = queue.report.get();
        let has_client = app.has_transfer_client();
        let needs = queue.needs.get();
        if report.is_null() && has_client && needs == 0 {
            return text("Checking your downloads…");
        }
        if report.as_bool() == Some(false) && needs == 0 {
            return text("Download status unavailable");
        }
        let mut line = vec![text_s(needs_sentence(needs))];
        if report.as_bool() == Some(false) {
            line.push(span_t(
                "quiet",
                " The download list could not be read.".into(),
            ));
        } else if let Some((before, title, after)) = next_sentence(&report) {
            line.push(span_kids(
                "quiet",
                vec![
                    text_s(format!(" {before}")),
                    span_t("sensitive-text", title),
                    text_s(after),
                ],
            ));
        } else if i_field(&report, &["active"]) > 0 {
            let active = i_field(&report, &["active"]);
            let noun = if active == 1 { "transfer" } else { "transfers" };
            line.push(span_t("quiet", format!(" {active} active {noun}.")));
        }
        line.into_any()
    };
    h2_cls("workspace-title headline", vec![dyn_v(body)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headline_counts_in_words_and_names_the_next_arrival() {
        assert_eq!(needs_sentence(0), "Nothing needs you.");
        assert_eq!(needs_sentence(1), "One thing needs you.");
        assert_eq!(needs_sentence(10), "Ten things need you.");
        assert_eq!(needs_sentence(1_200), "1,200 things need you.");
        let row = json!({ "title": "Night Ferry", "name": "x", "eta_secs": 720 });
        let (before, title, after) =
            next_sentence(&json!({ "arriving": [row], "arriving_total": 3 })).unwrap();
        assert_eq!(
            format!("{before}{title}{after}"),
            "Next ready: Night Ferry in 12m."
        );
        let row = json!({ "name": "x" });
        let (_, title, after) =
            next_sentence(&json!({ "arriving": [row], "arriving_total": 3 })).unwrap();
        assert_eq!(format!("{title}{after}"), "Three are on the way.");
        assert!(next_sentence(&json!({ "arriving": [] })).is_none());
    }
}
