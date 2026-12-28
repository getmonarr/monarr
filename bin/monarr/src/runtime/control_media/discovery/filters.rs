use super::{MediaKind, MonarrError, Query, Result, Value};

fn invalid(field: &str) -> MonarrError {
    MonarrError::Parse(format!("Invalid discovery filter '{field}'"))
}

fn text<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>> {
    if params[key].is_null() {
        return Ok(None);
    }
    params[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control))
        .map(Some)
        .ok_or_else(|| invalid(key))
}

fn two_letters(code: &str) -> bool {
    code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic())
}

pub(super) fn country(params: &Value, key: &str) -> Result<Option<String>> {
    text(params, key)?
        .map(|code| {
            if two_letters(code) {
                Ok(code.to_ascii_uppercase())
            } else {
                Err(invalid(key))
            }
        })
        .transpose()
}

pub(super) fn language(params: &Value) -> Result<Option<String>> {
    let Some(locale) = text(params, "language")? else {
        return Ok(None);
    };
    if two_letters(locale) {
        return Ok(Some(locale.to_ascii_lowercase()));
    }
    if let Some((lang, region)) = locale.split_once('-') {
        if two_letters(lang) && two_letters(region) {
            return Ok(Some(format!(
                "{}-{}",
                lang.to_ascii_lowercase(),
                region.to_ascii_uppercase()
            )));
        }
    }
    Err(MonarrError::Parse(
        "Use a language code such as en or en-US".into(),
    ))
}

fn ids(value: &str, field: &str) -> Result<String> {
    let valid = value.split([',', '|']).all(|id| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && id
                .parse::<u64>()
                .is_ok_and(|n| if field == "status" { n <= 5 } else { n > 0 })
    });
    if !valid || field == "network" && value.contains([',', '|']) {
        return Err(invalid(field));
    }
    Ok(value.to_owned())
}

fn sort(value: &str, tv: bool) -> Result<&str> {
    let sort = match value {
        "title" | "title_asc" => {
            if tv {
                "name.asc"
            } else {
                "title.asc"
            }
        }
        "year" | "release_date" | "newest" => {
            if tv {
                "first_air_date.desc"
            } else {
                "primary_release_date.desc"
            }
        }
        "rating" | "vote_average" => "vote_average.desc",
        "popularity" | "popular" => "popularity.desc",
        other => other,
    };
    if let Some((field, "asc" | "desc")) = sort.split_once('.') {
        if matches!(field, "popularity" | "vote_average" | "vote_count")
            || tv && matches!(field, "name" | "original_name" | "first_air_date")
            || !tv
                && matches!(
                    field,
                    "title" | "original_title" | "primary_release_date" | "revenue"
                )
        {
            return Ok(sort);
        }
    }
    Err(invalid("sortBy"))
}

fn range<T: PartialOrd>(
    out: &mut Query,
    params: &Value,
    field: &str,
    key: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<()> {
    let mut lower = None;
    for (suffix, op) in [("Gte", "gte"), ("Lte", "lte")] {
        let name = format!("{field}{suffix}");
        if let Some(value) = text(params, &name)? {
            let n = parse(value).ok_or_else(|| invalid(&name))?;
            if lower.as_ref().is_some_and(|min| min > &n) {
                return Err(MonarrError::Parse(format!(
                    "The minimum {field} exceeds the maximum"
                )));
            }
            lower = Some(n);
            out.push((format!("{key}.{op}"), value.into()));
        }
    }
    Ok(())
}

fn movie_certifications(out: &mut Query, params: &Value, tv: bool) -> Result<()> {
    let exact = text(params, "certification")?;
    let min = text(params, "certificationGte")?;
    let max = text(params, "certificationLte")?;
    let mode = text(params, "certificationMode")?;
    if exact.is_none() && min.is_none() && max.is_none() {
        return Ok(());
    }
    if tv {
        return Err(MonarrError::Parse(
            "TV discovery does not support certification filters. Remove the rating to continue."
                .into(),
        ));
    }
    let country = country(params, "certificationCountry")?.ok_or_else(|| {
        MonarrError::Parse("Choose a certification country for this rating".into())
    })?;
    let is_exact = exact.is_some();
    if is_exact == (min.is_some() || max.is_some())
        || mode.is_some_and(|m| m != if is_exact { "exact" } else { "range" })
    {
        return Err(MonarrError::Parse(
            "Choose either an exact certification or a range".into(),
        ));
    }
    out.push(("certification_country".into(), country));
    for (key, value) in [
        ("certification", exact),
        ("certification.gte", min),
        ("certification.lte", max),
    ] {
        if let Some(value) = value {
            if value.len() > 32 {
                return Err(invalid(key));
            }
            out.push((key.into(), value.into()));
        }
    }
    Ok(())
}

pub(super) fn append(out: &mut Query, params: &Value, kind: MediaKind) -> Result<()> {
    let tv = kind == MediaKind::Tv;
    if let Some(lang) = text(params, "original_language")? {
        if !two_letters(lang) {
            return Err(invalid("original language"));
        }
        out.push(("with_original_language".into(), lang.to_ascii_lowercase()));
    }
    for (key, provider) in [
        ("studio", "with_companies"),
        ("network", "with_networks"),
        ("keyword", "with_keywords"),
        ("keywords", "with_keywords"),
        ("excludeKeywords", "without_keywords"),
        ("status", "with_status"),
        ("watchProviders", "with_watch_providers"),
    ] {
        if let Some(value) = text(params, key)? {
            if !tv && matches!(key, "network" | "status") {
                return Err(invalid(key));
            }
            if key == "watchProviders" && params["watchRegion"].is_null() {
                return Err(MonarrError::Parse(
                    "Choose a watch region for these providers".into(),
                ));
            }
            out.push((provider.into(), ids(value, key)?));
        }
    }
    if let Some(region) = country(params, "watchRegion")? {
        out.push(("watch_region".into(), region));
    }
    if let Some(genre) = params
        .get("genre")
        .or_else(|| params.get("with_genres"))
        .filter(|v| !v.is_null())
    {
        let mapped = if let Some(id) = genre.as_u64() {
            id.to_string()
        } else {
            let raw = genre.as_str().ok_or_else(|| invalid("genre"))?;
            if raw.contains('|') {
                raw.to_owned()
            } else {
                map_discover_genre_token(raw)
            }
        };
        out.push(("with_genres".into(), ids(&mapped, "genre")?));
    }
    for key in ["sortBy", "sort", "sort_by"] {
        if let Some(value) = text(params, key)? {
            out.push(("sort_by".into(), sort(value, tv)?.into()));
            break;
        }
    }
    for (field, key, allowed) in [
        ("firstAirDate", "first_air_date", tv),
        ("primaryReleaseDate", "primary_release_date", !tv),
    ] {
        range(out, params, field, key, |value| {
            if !allowed || value.len() != 10 {
                return None;
            }
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
        })?;
    }
    range(out, params, "withRuntime", "with_runtime", |v| {
        v.parse::<u32>().ok()
    })?;
    range(out, params, "voteCount", "vote_count", |v| {
        v.parse::<u32>().ok()
    })?;
    range(out, params, "voteAverage", "vote_average", |v| {
        v.parse::<f64>().ok().filter(|v| (0.0..=10.0).contains(v))
    })?;
    movie_certifications(out, params, tv)
}

fn map_discover_genre_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .split([',', '|'])
            .all(|part| !part.trim().is_empty() && part.trim().chars().all(|c| c.is_ascii_digit()))
    {
        return trimmed.to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "action" => "28",
        "adventure" => "12",
        "animation" => "16",
        "comedy" => "35",
        "crime" => "80",
        "documentary" => "99",
        "drama" => "18",
        "family" => "10751",
        "fantasy" => "14",
        "history" => "36",
        "horror" => "27",
        "music" => "10402",
        "mystery" => "9648",
        "romance" => "10749",
        "science fiction" | "sci-fi" => "878",
        "thriller" => "53",
        "war" => "10752",
        "western" => "37",
        _ => "",
    }
    .to_string()
}
