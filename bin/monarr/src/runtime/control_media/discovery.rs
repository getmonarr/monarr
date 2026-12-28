//! Map explicit discovery operations to TMDB. The response type determines
//! whether a catalog lookup is meaningful. A person or a collection can have
//! exactly the same numeric ID as an unrelated movie.
use monarr_core::{MediaKind, MonarrError, Result};
use serde_json::Value;

mod filters;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResponseKind {
    Titles(Option<MediaKind>),
    Title(u64),
    Record(u64),
    Season { show: u64, number: u64 },
    Metadata,
}

impl ResponseKind {
    pub(super) fn verify(self, raw: &Value) -> Result<()> {
        let matches = match self {
            Self::Title(id) | Self::Record(id) => raw["id"].as_u64() == Some(id),
            Self::Season { show, number } => {
                raw["season_number"].as_u64() == Some(number)
                    && raw["episodes"].as_array().is_some_and(|episodes| {
                        episodes.iter().all(|episode| {
                            episode["season_number"].as_u64() == Some(number)
                                && episode["show_id"].as_u64() == Some(show)
                        })
                    })
            }
            Self::Titles(_) => raw["results"].is_array(),
            Self::Metadata => true,
        };
        if !matches {
            return Err(MonarrError::Network(
                "TMDB returned a different or incomplete record".into(),
            ));
        }
        Ok(())
    }
}

type Query = Vec<(String, String)>;
type Plan = (String, Query, ResponseKind);

pub(super) fn plan(params: &Value, mode: &str, kind: MediaKind, page: u64) -> Result<Plan> {
    use ResponseKind::*;
    let mt = match kind {
        MediaKind::Movie => "movie",
        MediaKind::Tv => "tv",
        _ => {
            return Err(MonarrError::Parse(
                "Select movies or TV for discovery".into(),
            ))
        }
    };
    let id = || {
        params
            .get("tmdb_id")
            .or_else(|| params.get("id"))
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or_else(|| MonarrError::Parse("A positive TMDB ID is required".into()))
    };
    let query = || {
        params
            .get("query")
            .or_else(|| params.get("q"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| {
                !text.is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)
            })
            .ok_or_else(|| MonarrError::Parse("Enter a search term of up to 512 bytes".into()))
    };
    let mut pairs = Query::new();
    if let Some(language) = filters::language(params)? {
        pairs.push(("language".into(), language));
    }
    let (path, response) = match mode {
        "genres" => (format!("genre/{mt}/list"), Metadata),
        "detail" => {
            let id = id()?;
            pairs.push(("append_to_response".into(), "external_ids".into()));
            (format!("{mt}/{id}"), Title(id))
        }
        "collection" | "person" | "person_credits" | "company" | "network" | "keyword" => {
            let id = id()?;
            let path = match mode {
                "person_credits" => format!("person/{id}/combined_credits"),
                _ => format!("{mode}/{id}"),
            };
            (path, Record(id))
        }
        "season" if kind == MediaKind::Tv => {
            let show = id()?;
            let number = params["season_number"].as_u64().ok_or_else(|| {
                MonarrError::Parse("A non-negative season number is required".into())
            })?;
            (
                format!("tv/{show}/season/{number}"),
                Season { show, number },
            )
        }
        "watch_regions" => ("watch/providers/regions".into(), Metadata),
        "watch_providers" => {
            if let Some(region) = filters::country(params, "watchRegion")? {
                pairs.push(("watch_region".into(), region));
            }
            (format!("watch/providers/{mt}"), Metadata)
        }
        "certifications" => (format!("certification/{mt}/list"), Metadata),
        _ => {
            pairs.push(("page".into(), page.to_string()));
            match mode {
                "recommendations" | "similar" => {
                    (format!("{mt}/{}/{mode}", id()?), Titles(Some(kind)))
                }
                "trending_all" => ("trending/all/week".into(), Titles(None)),
                "trending" => (format!("trending/{mt}/week"), Titles(Some(kind))),
                "upcoming_movies" => ("movie/upcoming".into(), Titles(Some(MediaKind::Movie))),
                "upcoming_tv" => ("tv/on_the_air".into(), Titles(Some(MediaKind::Tv))),
                "company_search" | "keyword_search" => {
                    let entity = if mode == "company_search" {
                        "company"
                    } else {
                        "keyword"
                    };
                    pairs.push(("query".into(), query()?.into()));
                    (format!("search/{entity}"), Metadata)
                }
                "search_multi" => {
                    pairs.push(("query".into(), query()?.into()));
                    pairs.push(("include_adult".into(), "false".into()));
                    ("search/multi".into(), Titles(None))
                }
                "" | "search" | "discover" | "studio_search" => {
                    let response = if mode == "studio_search" {
                        Metadata
                    } else {
                        Titles(Some(kind))
                    };
                    if params["trending"].as_bool() == Some(true) {
                        return Ok((format!("trending/{mt}/week"), pairs, response));
                    }
                    pairs.push(("include_adult".into(), "false".into()));
                    if let Some(year) = params["year"].as_u64() {
                        let key = if kind == MediaKind::Tv {
                            "first_air_date_year"
                        } else {
                            "primary_release_year"
                        };
                        pairs.push((key.into(), year.to_string()));
                    }
                    if mode == "search" || params["query"].is_string() || params["q"].is_string() {
                        pairs.push(("query".into(), query()?.into()));
                        (format!("search/{mt}"), response)
                    } else {
                        filters::append(&mut pairs, params, kind)?;
                        (format!("discover/{mt}"), response)
                    }
                }
                _ => return Err(MonarrError::Parse("Unsupported discovery operation".into())),
            }
        }
    };
    Ok((path, pairs, response))
}
