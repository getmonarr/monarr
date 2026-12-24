//! An episode number can identify different stories in different release
//! orders. A matching duration alone cannot resolve that ambiguity.
use monarr_scoring::{canonical_title_matches, parse_episode_title};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct Episode {
    pub series: String,
    pub season: i64,
    pub number: i64,
    pub title: String,
}

#[derive(PartialEq)]
enum Label {
    NumberOnly,
    Titled,
    ConflictingTitle,
}

pub(super) fn words(text: &str) -> String {
    text.to_lowercase()
        .replace(['\'', '’'], "")
        .replace('&', " and ")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn media_suffix(text: &str) -> bool {
    let text = text.trim_start();
    matches!(
        text.split_whitespace().next(),
        None | Some(
            "480p"
                | "576p"
                | "720p"
                | "1080p"
                | "1080i"
                | "2160p"
                | "webdl"
                | "webrip"
                | "bluray"
                | "hdtv"
                | "repack"
                | "proper"
        )
    ) || text.starts_with("web dl ")
        || text.starts_with("web rip ")
}

impl Episode {
    fn label(&self, path: &Path) -> Option<Label> {
        let file = parse_episode_title(path.file_stem()?.to_str()?);
        let ([season], [number]) = (
            file.season_numbers.as_slice(),
            file.episode_numbers.as_slice(),
        ) else {
            return None;
        };
        if i64::from(*season) != self.season || i64::from(*number) != self.number {
            return None;
        }
        let name = words(file.single_episode_suffix()?);
        let title = words(&self.title);
        let series = words(&self.series);
        if series.is_empty() || title.is_empty() {
            return None;
        }
        // A registered series can be prefixed with its studio or creator,
        // or have a parenthetical qualifier on the release.
        let release = words(file.series_title.split(" (").next()?);
        let suffix = |full: &str, short: &str| {
            short.contains(' ') && full.strip_suffix(short).is_some_and(|s| s.ends_with(' '))
        };
        if !file.series_title.is_empty()
            && !canonical_title_matches(&file.series_title, &self.series, &[])
            && release != series
            && !suffix(&series, &release)
            && !suffix(&release, &series)
        {
            return None;
        }
        let matches = |title: &str| {
            !title.is_empty()
                && name.strip_prefix(title).is_some_and(|tail| {
                    tail.is_empty() || tail.starts_with(' ') && media_suffix(tail)
                })
        };
        if matches(&title)
            || title
                .strip_prefix(&format!("{series} "))
                .is_some_and(matches)
        {
            Some(Label::Titled)
        } else if media_suffix(&name) || matches(&format!("episode {}", self.number)) {
            Some(Label::NumberOnly)
        } else {
            Some(Label::ConflictingTitle)
        }
    }

    /// A positively titled replacement can correct an old mismatched story
    /// in the catalog. The old file still has to be preserved for review.
    pub fn can_prefer(&self, old: &Path, new: &Path) -> bool {
        matches!(
            (self.label(old), self.label(new)),
            (Some(_), Some(Label::Titled))
                | (
                    Some(Label::Titled | Label::NumberOnly),
                    Some(Label::NumberOnly)
                )
        )
    }

    // A disagreement is never an ordinary match. A separate archive review
    // must resolve every title and verify the actual retained audio.
    pub(super) fn conflict(&self, old: &Path, new: &Path) -> bool {
        self.label(old) == Some(Label::ConflictingTitle) && self.label(new) == Some(Label::Titled)
    }
    pub(super) fn matches_story(&self, old: &Path, other: &Self) -> bool {
        self.series == other.series
            && self.season == other.season
            && self.number != other.number
            && Self {
                title: other.title.clone(),
                ..self.clone()
            }
            .label(old)
                == Some(Label::Titled)
    }

    pub fn can_retire(&self, old: &Path, new: &Path) -> bool {
        [old, new]
            .iter()
            .all(|p| matches!(self.label(p), Some(Label::Titled | Label::NumberOnly)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_order_requires_catalog_corroboration_before_retirement() {
        let episode = Episode {
            series: "Example".into(),
            season: 1,
            number: 2,
            title: "Teacher’s Pet".into(),
        };
        let old = Path::new("Example.S01E02.Pilot.1080p.WEB-DL.mkv");
        let right = Path::new("Example.S01E02.Teachers.Pet.720p.WEB-DL.mkv");
        let plain = Path::new("Example.S01E02.1080p.WEB-DL.mkv");
        assert!(episode.can_prefer(old, right));
        let pilot = Episode {
            number: 1,
            title: "Pilot".into(),
            ..episode.clone()
        };
        assert!(episode.conflict(old, right));
        assert!(episode.matches_story(old, &pilot));
        assert!(!episode.matches_story(
            old,
            &Episode {
                season: 2,
                ..pilot.clone()
            }
        ));
        assert!(!episode.matches_story(
            old,
            &Episode {
                series: "Unrelated".into(),
                ..pilot
            }
        ));
        assert!(!episode.conflict(plain, right));
        assert!(!episode.can_retire(old, right));
        assert!(episode.can_prefer(plain, right));
        assert!(episode.can_retire(plain, right));
        assert!(episode.can_prefer(right, plain));
        assert!(episode.can_prefer(old, Path::new("Example.1x02.Teachers.Pet.WEB-DL.720p.mkv")));
        assert!(!episode.can_prefer(old, plain));
        for wrong in [
            "Example.S01E02.Pilot.720p.mkv",
            "Example.S01E02.Teachers.Pet.II.720p.mkv",
            "Example.S01E03.Teachers.Pet.720p.mkv",
            "Example.S01E02-E03.Teachers.Pet.720p.mkv",
            "Unexpected.S01E02.Teachers.Pet.720p.mkv",
        ] {
            assert!(!episode.can_prefer(old, Path::new(wrong)), "{wrong}");
            assert!(!episode.can_retire(plain, Path::new(wrong)), "{wrong}");
        }
    }
}
