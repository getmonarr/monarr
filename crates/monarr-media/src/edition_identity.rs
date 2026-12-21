//! Strict identity hints for release folders and their video files. A WEB
//! quality alone cannot tell us which service published the series.

use monarr_scoring::{canonical_btn_web_source, parse_episode_title};

fn service(token: &str) -> Option<&'static str> {
    match canonical_btn_web_source(token)? {
        "NF" => Some("Netflix"),
        "AMZN" => Some("Prime Video"),
        "ATVP" => Some("Apple TV+"),
        "DSNP" => Some("Disney+"),
        "HMAX" => Some("HBO Max"),
        "MAX" => Some("Max"),
        "HULU" => Some("Hulu"),
        "PMTP" => Some("Paramount+"),
        "PCOK" => Some("Peacock"),
        _ => None,
    }
}

fn number(raw: &str) -> Option<u32> {
    if raw.len() != 2 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok().filter(|n| *n > 0)
}

pub(crate) fn release_parts(filename: &str) -> Option<(String, String, u32, Option<u32>)> {
    if filename.contains(['/', '\\', '_'])
        || filename
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let tokens: Vec<_> = filename.split('.').collect();
    let mut marker = None;
    let mut resolution = None;
    let mut web = None;
    for (i, part) in tokens.iter().enumerate() {
        if part.is_empty() {
            return None;
        }
        let upper = part.to_ascii_uppercase();
        match upper.as_str() {
            "WEB-DL" | "WEBRIP" => {
                web.replace(i).is_none().then_some(())?;
            }
            "480P" | "540P" | "576P" | "720P" | "1080P" | "2160P" => {
                resolution.replace(i).is_none().then_some(())?;
            }
            "SAMPLE" | "TRAILER" | "SRT" | "ASS" | "NFO" | "TXT" => return None,
            _ if matches!(upper.as_bytes(), [b'S' | b'E', b'0'..=b'9', ..]) => {
                // No ranges, repeated numbering, split episodes, or specials.
                let code = upper.strip_prefix('S')?;
                let (s, e) = match code.split_once('E') {
                    Some((s, e)) => (number(s)?, Some(number(e)?)),
                    None => (number(code)?, None),
                };
                marker.replace((i, s, e)).is_none().then_some(())?;
            }
            _ => {}
        }
    }
    let (start, season, episode) = marker?;
    let res = resolution?;
    if start == 0 || start >= res || web? != res + 2 || (episode.is_none() && start + 1 != res) {
        return None;
    }
    let source = service(tokens[res + 1])?;
    // Require a distinctive title token, independent of release tags and year.
    if !tokens[..start].iter().any(|word| {
        word.chars().any(char::is_alphabetic)
            && !matches!(
                word.to_ascii_lowercase().as_str(),
                "a" | "an"
                    | "the"
                    | "tv"
                    | "series"
                    | "show"
                    | "season"
                    | "episode"
                    | "episodes"
                    | "unknown"
                    | "untitled"
                    | "video"
                    | "title"
                    | "pack"
                    | "complete"
                    | "test"
            )
    }) {
        return None;
    }
    // Keep the full display title including a year. Fuzzy search matching can
    // drop a trailing year and would collapse different adaptations.
    let title = tokens[..start].join(" ");
    let parsed = parse_episode_title(filename);
    if parsed.series_title != title
        || parsed.season_numbers != [season as i32]
        || parsed
            .episode_numbers
            .iter()
            .copied()
            .ne(episode.map(|n| n as i32))
        || parsed.is_split_episode
        || parsed.full_season != episode.is_none()
    {
        return None;
    }
    Some((title, source.to_owned(), season, episode))
}

#[cfg(test)]
mod tests {
    use super::release_parts;

    #[test]
    fn identifies_season_packs_and_numbered_files_independently_of_quality() {
        for (name, season, episode) in [
            ("Ms.Rachel.S01.720p.NF.WEB-DL.AAC2.0.H.264-NTb", 1, None),
            ("Ms.Rachel.S02.720p.NF.WEB-DL.AAC2.0.H.264-NTb", 2, None),
            ("Ms.Rachel.S01E01.1080p.NF.WEB-DL.AAC2.0.H.264-SNAKE.mkv", 1, Some(1)),
            ("Ms.Rachel.S01E01.Learn.to.Talk.Whats.in.the.box.Speech.and.Toddler.Learning.720p.NF.WEB-DL.AAC2.0.H.264-NTb.mkv", 1, Some(1)),
        ] {
            assert_eq!(release_parts(name), Some(("Ms Rachel".into(), "Netflix".into(), season, episode)), "{name}");
        }
    }

    #[test]
    fn retains_distinguishing_year_and_service() {
        let first = release_parts("North.Shore.2004.S01.720p.NF.WEBRip").unwrap();
        let second = release_parts("North.Shore.2023.S01.720p.NF.WEBRip").unwrap();
        assert_eq!(first.0, "North Shore 2004");
        assert_eq!(second.0, "North Shore 2023");
        let other = release_parts("North.Shore.2023.S01E02.1080p.AMZN.WEB-DL.mkv").unwrap();
        assert_eq!(second.0, other.0);
        assert_ne!(second.1, other.1);
    }

    #[test]
    fn rejects_ambiguous_unrelated_and_incomplete_releases() {
        for name in [
            "Ms Rachel - Songs for Littles - S01E01.mp4",
            "Ms.Rachel.S01E01.1080p.WEB-DL.mkv",
            "Ms.Rachel.S01E01.NF.1080p.WEB-DL.mkv",
            "Ms.Rachel.S01E01.1080p.UNKNOWN.WEB-DL.mkv",
            "Ms.Rachel.S01E01.1080p.NF.BluRay.mkv",
            "Ms.Rachel.S01E01E02.1080p.NF.WEB-DL.mkv",
            "Ms.Rachel.S01E01.S02E01.1080p.NF.WEB-DL.mkv",
            "Ms.Rachel.S01-S02.1080p.NF.WEB-DL",
            "Ms.Rachel.S00E00.1080p.NF.WEB-DL.mkv",
            "Ms.Rachel.S01E01.1080p.NF.WEB-DL.srt",
            "Ms.Rachel.S01.1080p.NF.WEB-DL.720p.AMZN.WEBRip",
            "TV.Show.S01.1080p.NF.WEB-DL",
            "S01E01.1080p.NF.WEB-DL.mkv",
        ] {
            assert_eq!(release_parts(name), None, "{name}");
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn corroborated_packs_retain_files_and_conflicting_releases_stay_separate(
) -> monarr_core::Result<()> {
    use monarr_db::{rusqlite::params, Database};
    let db = Database::open_in_memory()?;
    db.with_conn(|conn| {
        let err=|e:monarr_db::rusqlite::Error|monarr_core::MonarrError::Database(e.to_string());
        for (id,series,season,tag,single) in [
            ("fs:tv:one","Family.Show",1,"NF",false),("fs:tv:two","Family.Show",2,"NF",false),
            ("fs:tv:three","Family.Show",1,"NF",true),("fs:tv:other","Family.Show",3,"AMZN",false),
            ("fs:tv:mixed","Family.Show",4,"NF",false)]{
            let coord=if single{"E01"}else{""};
            let title=format!("{series}.S{season:02}{coord}.720p.{tag}.WEB-DL.x264-GRP");
            let root=format!("/library/tv/{title}{}",if single{".mkv"}else{""});
            conn.execute("INSERT INTO catalog_items(id,kind,title,root_path,monitored,quality_profile,status,metadata_json,created_at,updated_at) VALUES(?1,'tv',?2,?3,1,'default','available',json_object('source_app','filesystem'),datetime('now'),datetime('now'))",params![id,title,root]).map_err(err)?;
            for ep in 1..=if single{1}else{2}{
                let show=if season==4 && ep==2{"Other.Series"}else{series};
                let path=if single {root.clone()}else{format!("{root}/{show}.S{season:02}E{ep:02}.Learn.720p.{tag}.WEB-DL.x264-GRP.mkv")};
                conn.execute("INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at) VALUES(?1,?2,?3,1,2,0,datetime('now'))",params![format!("{id}:{ep}"),id,path]).map_err(err)?;
            }
        }
        Ok(())
    }).await?;
    let scan = || db.consolidate_tv_locations(Default::default(), Some(release_parts));
    assert_eq!(scan().await?, 2);
    assert_eq!(scan().await?, 0);
    let item = db.get_catalog_item("fs:tv:one").await?.unwrap();
    assert_eq!(item.title, "Family Show (Netflix)");
    assert_eq!(db.list_media_files(Some(item.id)).await?.len(), 5);
    assert_eq!(db.list_media_files(None).await?.len(), 9);
    assert_eq!(db.list_catalog_items(None).await?.len(), 3);
    assert_eq!(db.tv_series_locations().await?.len(), 2);
    Ok(())
}
