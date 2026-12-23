//! Finds the library title a release name belongs to, so that a transfer Monarr
//! did not start itself still shows its poster. Only the picture depends on
//! this. Nothing is imported, kept or removed because of it.
use super::MediaKind;
use monarr_scoring::parser::{
    canonical_title_matches, normalize_search_title, parse_episode_title, parse_movie_title,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

struct Known {
    id: String,
    kind: MediaKind,
    year: Option<u16>,
    title: String,
    others: Vec<String>,
}

#[derive(Default)]
pub(super) struct Names {
    known: Vec<Known>,
    by_key: HashMap<String, Vec<usize>>,
}

/// Every form in which the matcher may find two titles equal.
fn keys(title: &str) -> [String; 2] {
    let words = title.to_ascii_lowercase().replace('&', " and ");
    let mut words: Vec<&str> = words
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() > 1 && words.last().is_some_and(|w| year(w).is_some()) {
        words.pop();
    }
    if words.len() > 1 && matches!(words[0], "the" | "a" | "an") {
        words.remove(0);
    }
    [normalize_search_title(title), words.concat()]
}

fn year(word: &str) -> Option<u16> {
    let digits = word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| word.parse().ok()).flatten()
}

impl Names {
    pub fn add(
        &mut self,
        id: String,
        kind: MediaKind,
        title: String,
        year: Option<u16>,
        metadata: &Value,
    ) {
        let mut others: Vec<String> = ["alternative_titles", "alternate_titles"]
            .iter()
            .filter_map(|key| metadata.get(key)?.as_array())
            .flatten()
            .filter_map(|other| Some(other.as_str()?.trim().to_string()))
            .collect();
        others.extend(
            metadata
                .get("original_title")
                .and_then(Value::as_str)
                .map(str::to_string),
        );
        others.retain(|other| !other.is_empty());
        let place = self.known.len();
        let found: HashSet<String> = std::iter::once(&title)
            .chain(&others)
            .flat_map(|title| keys(title))
            .filter(|key| !key.is_empty())
            .collect();
        for key in found {
            self.by_key.entry(key).or_default().push(place);
        }
        self.known.push(Known {
            id,
            kind,
            year,
            title,
            others,
        });
    }

    /// The one title that fits. Two that fit are no answer.
    pub fn find(&self, release: &str) -> Option<&str> {
        let show = parse_episode_title(release);
        let is_show = show.full_season
            || show.air_date.is_some()
            || !show.season_numbers.is_empty()
            || !show.episode_numbers.is_empty()
            || !show.absolute_episode_numbers.is_empty();
        if is_show {
            let release_year = show.series_title.split_whitespace().skip(1).last();
            let release_year = release_year
                .map(|w| w.trim_matches(['(', ')', '[', ']']))
                .and_then(year);
            return self.only(
                MediaKind::Tv,
                &[&show.series_title, &show.clean_series_title],
                release_year,
            );
        }
        let film = parse_movie_title(release);
        // Films share names far more often. Without a year there is no telling.
        film.year?;
        let titles: Vec<&str> = film.movie_titles.iter().map(String::as_str).collect();
        self.only(MediaKind::Movie, &titles, film.year)
    }

    fn only(&self, kind: MediaKind, titles: &[&str], release_year: Option<u16>) -> Option<&str> {
        let places: HashSet<usize> = titles
            .iter()
            .flat_map(|title| keys(title))
            .filter_map(|key| self.by_key.get(&key))
            .flatten()
            .copied()
            .collect();
        let mut fits = places
            .into_iter()
            .map(|at| &self.known[at])
            .filter(|known| {
                known.kind == kind
                    && known.year.zip(release_year).is_none_or(|(ours, theirs)| {
                        let named = |title: &str| title.contains(&theirs.to_string());
                        ours.abs_diff(theirs) <= 1
                            || kind == MediaKind::Tv
                                && (named(&known.title) || known.others.iter().any(|o| named(o)))
                    })
                    && titles
                        .iter()
                        .any(|title| canonical_title_matches(title, &known.title, &known.others))
            });
        let one = fits.next()?;
        fits.next().is_none().then_some(one.id.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names() -> Names {
        let mut names = Names::default();
        for (id, kind, title, year, metadata) in [
            (
                "harbor",
                MediaKind::Tv,
                "Glass Harbor",
                Some(2021),
                json!({}),
            ),
            (
                "harbor-film",
                MediaKind::Movie,
                "Glass Harbor",
                Some(2010),
                json!({}),
            ),
            (
                "ferry",
                MediaKind::Movie,
                "The Night Ferry",
                Some(2019),
                json!({ "alternative_titles": ["Le Ferry de Nuit"] }),
            ),
            ("tide-old", MediaKind::Tv, "Tide", Some(1978), json!({})),
            ("tide-new", MediaKind::Tv, "Tide", Some(2004), json!({})),
            ("law", MediaKind::Tv, "Rope & Anchor", Some(1999), json!({})),
            ("numbers", MediaKind::Tv, "1899", Some(2022), json!({})),
        ] {
            names.add(id.into(), kind, title.into(), year, &metadata);
        }
        names
    }

    #[test]
    fn a_release_finds_its_one_title() {
        let names = names();
        for (release, id) in [
            ("Glass.Harbor.S02E04.720p.WEB-DL-GRP", Some("harbor")),
            ("Glass.Harbor.S02.1080p.BluRay.x264-GRP", Some("harbor")),
            ("Glass Harbor 2021 S01E01 720p HDTV", Some("harbor")),
            (
                "Glass.Harbor.2010.1080p.BluRay.x264-GRP",
                Some("harbor-film"),
            ),
            ("The.Night.Ferry.2019.2160p.WEB-DL-GRP", Some("ferry")),
            ("Le.Ferry.de.Nuit.2019.1080p.BluRay-GRP", Some("ferry")),
            ("Rope.and.Anchor.S20E01.720p.HDTV-GRP", Some("law")),
            ("1899.S01E01.1080p.WEB-DL-GRP", Some("numbers")),
            ("Tide.2004.S01E01.720p.BluRay-GRP", Some("tide-new")),
            // Two series fit, and nothing says which one.
            ("Tide.S01E01.720p.BluRay-GRP", None),
            // Another film or series of that name.
            ("Glass.Harbor.1995.1080p.BluRay.x264-GRP", None),
            ("Glass.Harbor.1960.S01E01.480p.DVDRip-GRP", None),
            // A longer name is another title, and no year is no proof.
            ("Glass.Harbor.Nights.S01E01.720p.WEB-GRP", None),
            ("The.Night.Ferry.1080p.WEB-DL-GRP", None),
            ("", None),
        ] {
            assert_eq!(names.find(release), id, "{release}");
        }
    }
}
