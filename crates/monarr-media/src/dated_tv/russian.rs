use super::{words, CatalogNode, MediaManager};
use chrono::Datelike;

impl MediaManager {
    pub fn russian_youtube_edition(series: &str) -> bool {
        series.strip_suffix(" (RU)").is_some_and(|s| !s.is_empty())
    }

    /// Parse one numbered Russian episode, never a substring in a list of episodes.
    /// The caller independently verifies the release day and source.
    pub fn russian_youtube_episode(series: &str, node: &CatalogNode, upload: &str) -> Option<u32> {
        let series = words(series.strip_suffix(" (RU)")?);
        let episode = words(&node.title);
        let title = words(upload);
        if series.is_empty()
            || !episode.chars().any(russian_letter)
            || episode.split_whitespace().any(|w| w == "серия")
            || title.split_whitespace().any(excluded)
        {
            return None;
        }

        // Only the exact series name may follow the terminal episode number.
        let (heading, tail) = title.rsplit_once(" серия ")?;
        let (number, suffix) = tail.split_once(' ').unwrap_or((tail, ""));
        if !suffix.is_empty() && suffix != series {
            return None;
        }
        let number = number.parse::<u32>().ok().filter(|n| *n > 0)?;
        let expected = &node.domain_meta["absolute_episode_number"];
        if !expected.is_null() && expected.as_u64() != Some(u64::from(number)) {
            return None;
        }

        // The complete episode title must be adjacent to the marker. A local
        // channel name can precede it, separated by a premiere label or an
        // explicit delimiter. Never consume extra words as part of the title.
        let prefix = heading.strip_suffix(&episode)?;
        if prefix.is_empty() {
            return Some(number);
        }
        let parts: Vec<_> = prefix.strip_suffix(' ')?.split_whitespace().collect();
        let (brand, premiere) = match parts.as_slice() {
            [brand @ .., "новая", "серия", year]
                if year.parse::<i32>().ok() == Some(node.air_or_release_at?.year()) =>
            {
                (brand, true)
            }
            [brand @ .., "новая", "серия"] => (brand, true),
            other => (other, false),
        };
        if brand.contains(&"серия") {
            return None;
        }
        let brand = brand.join(" ");
        if !brand.is_empty() && brand != series {
            if !brand.chars().all(|c| c == ' ' || russian_letter(c)) {
                return None;
            }
            if !premiere {
                let end = upload.find(|c: char| !c.is_alphanumeric() && !c.is_whitespace())?;
                if suffix != series || words(&upload[..end]) != brand {
                    return None;
                }
            }
        }
        Some(number)
    }
}

fn russian_letter(c: char) -> bool {
    matches!(c, 'а'..='я' | 'ё')
}

fn excluded(word: &str) -> bool {
    matches!(
        word,
        "серий"
            | "серии"
            | "эфир"
            | "стрим"
            | "промо"
            | "анонс"
            | "тизер"
            | "трейлер"
            | "отрывок"
            | "фрагмент"
            | "шортс"
            | "марафон"
            | "live"
            | "livestream"
            | "shorts"
            | "promo"
            | "preview"
            | "teaser"
            | "trailer"
            | "compilation"
            | "highlights"
    ) || ["сборник", "подборк", "компиляц", "трансляц"]
        .into_iter()
        .any(|s| word.starts_with(s))
}
