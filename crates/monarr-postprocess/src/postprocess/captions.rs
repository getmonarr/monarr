//! Explicit YouTube caption jobs. Each video has its own revision, claim and output.
use super::*;
use monarr_kernel::admission::OperationResources;

pub fn capabilities() -> Value {
    json!({"youtube": true})
}

pub(crate) fn pending(
    conn: &monarr_db::rusqlite::Connection,
    item: &str,
    lang: &str,
) -> Result<HashSet<String>> {
    let db_error = |err: monarr_db::rusqlite::Error| MonarrError::Database(err.to_string());
    let mut stmt = conn
        .prepare_cached(
            "SELECT media_file_id,json_extract(detail_json,'$.language')
            FROM postprocess_jobs WHERE catalog_item_id=?1
            AND module_id='subtitles' AND dry_run=0 AND media_file_id IS NOT NULL
            AND status IN ('queued','running','retry_wait')
            AND json_extract(detail_json,'$.action')='youtube_captions'
            AND json_type(detail_json,'$.language')='text'",
        )
        .map_err(db_error)?;
    let target = normalize_lang_code(lang);
    let mut rows = stmt.query([item]).map_err(db_error)?;
    let mut files = HashSet::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        let code: String = row.get(1).map_err(db_error)?;
        if normalize_lang_code(&code) == target {
            files.insert(row.get(0).map_err(db_error)?);
        }
    }
    Ok(files)
}

fn check_language(s: &str) -> Result<String> {
    if s.len() != 2
        || !s.bytes().all(|c| c.is_ascii_lowercase())
        || crate::subtitle_language_name(s).is_none()
    {
        return Err(MonarrError::Parse(
            "Choose a two-letter language code, such as en or es.".into(),
        ));
    }
    Ok(normalize_lang_code(s))
}

fn video_id<'a>(linked: &'a [String], confirmed: &'a str) -> Result<&'a str> {
    let id = match linked {
        [] => confirmed,
        [id] if confirmed.is_empty() || confirmed == id => id.as_str(),
        _ => {
            return Err(MonarrError::Policy(
                "Conflicting YouTube sources. Check the video link for this file.".into(),
            ))
        }
    };
    if id.len() != 11
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(MonarrError::Parse(
            "No linked video. Enter the exact 11-character YouTube video ID.".into(),
        ));
    }
    Ok(id)
}

pub async fn links(
    db: &Database,
    item: &str,
) -> Result<std::collections::HashMap<String, Vec<String>>> {
    let item = item.to_owned();
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT v.media_file_id, v.video_id FROM youtube_videos v JOIN media_files f ON f.id=v.media_file_id WHERE f.catalog_item_id=?1 AND f.superseded=0",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([item], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = std::collections::HashMap::<String, Vec<String>>::new();
        for row in rows {
            let (id, video) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            out.entry(id).or_default().push(video);
        }
        Ok(out)
    })
    .await
}

#[cfg(test)]
fn available_tracks(metadata: &Value, id: &str) -> Result<Value> {
    if metadata["id"].as_str() != Some(id) {
        return Err(MonarrError::Policy(
            "YouTube returned a different video.".into(),
        ));
    }
    let languages = |kind: &str| {
        metadata[kind]
            .as_object()
            .into_iter()
            .flat_map(|rows| rows.iter())
            .filter(|(lang, formats)| {
                check_language(lang).is_ok()
                    && formats
                        .as_array()
                        .is_some_and(|a| a.iter().any(|f| f["ext"] == "vtt"))
            })
            .map(|(key, _)| key.to_owned())
            .collect::<Vec<_>>()
    };
    Ok(
        json!({"video_id":id,"creator":languages("subtitles"),"automatic":languages("automatic_captions")}),
    )
}

#[cfg(not(test))]
use monarr_kernel::youtube::{native_caption, native_tracks};
#[cfg(test)]
use tests::{native_caption, native_tracks};

/// Only return language codes. The raw extractor response contains temporary signed URLs.
pub async fn languages(
    db: &Database,
    admission: &SharedAdmissionController,
    item: &str,
    fid: &str,
    req: &Value,
) -> Result<Value> {
    db.verified_media_file(fid)
        .await?
        .filter(|file| file.catalog_item_id == item)
        .ok_or_else(|| MonarrError::NotFound("No verified video for this title.".into()))?;
    let ids = links(db, item).await?.remove(fid).unwrap_or_default();
    let id = video_id(&ids, req["video_id"].as_str().unwrap_or("").trim())?;
    let _lease = admission
        .acquire_operation(OperationResources::new(AdmissionKind::Ytdlp).with_default_memory())
        .await?;
    if let Some((_, tracks)) = native_tracks(id).await {
        let codes = |auto: bool| {
            tracks
                .iter()
                .filter(|(lang, a, _)| *a == auto && check_language(lang).is_ok())
                .map(|(l, _, _)| l)
                .collect::<std::collections::BTreeSet<_>>()
        };
        return Ok(json!({"video_id":id,"creator":codes(false),"automatic":codes(true)}));
    }
    Err(MonarrError::Network(
        "No readable public captions for this video.".into(),
    ))
}

pub fn is_caption_job(req: &Value) -> bool {
    matches!(req["action"].as_str(), Some("youtube_captions"))
}

pub async fn prepare(db: &Database, item: &str, fid: &str, req: &Value) -> Result<Value> {
    let file = db
        .verified_media_file(fid)
        .await?
        .filter(|f| f.catalog_item_id == item)
        .ok_or_else(|| {
            MonarrError::NotFound("No verified file for this title. Refresh the library.".into())
        })?;
    let rev = subtitle_file_revision(&file.path)
        .ok_or_else(|| MonarrError::Policy("Video file is unavailable.".into()))?;
    let lang = req["language"].as_str().unwrap_or("");
    let canonical = check_language(lang)?;
    if discover_all_sidecars(&file.path).iter().any(|s| {
        !s.forced
            && s.language
                .as_deref()
                .is_some_and(|l| normalize_lang_code(l) == canonical)
    }) {
        return Err(MonarrError::Policy(format!(
            "A {lang} subtitle already exists. The existing file was kept."
        )));
    }
    let mut out = json!({"action":req["action"],"language":lang,"file_revision":rev});
    match req["action"].as_str() {
        Some("youtube_captions") => {
            let ids = links(db, item).await?.remove(fid).unwrap_or_default();
            let video = video_id(&ids, req["video_id"].as_str().unwrap_or("").trim())?;
            out["video_id"] = json!(video);
            out["automatic"] = json!(req["automatic"].as_bool().unwrap_or(false));
        }
        _ => return Err(MonarrError::Parse("Invalid caption action.".into())),
    }
    Ok(out)
}

pub(super) async fn generate(
    ctx: &JobContext,
    job: &PostProcessJobRecord,
    file: &LoadedMediaContext,
    fid: &str,
) -> Result<(Vec<u8>, &'static str)> {
    if job.dry_run || job.catalog_item_id.as_deref() != Some(file.catalog_item_id.as_str()) {
        return Err(MonarrError::Policy(
            "Caption job has no confirmed target.".into(),
        ));
    }
    let req = prepare(&ctx.db, &file.catalog_item_id, fid, &job.detail_json).await?;
    if req["file_revision"] != job.detail_json["file_revision"] {
        return Err(MonarrError::Policy(
            "Video changed since selection. Select it again.".into(),
        ));
    }
    let lang = req["language"].as_str().unwrap_or_default();
    let dir = tempfile::tempdir()?;
    let temp = dir.path();
    let _lease = ctx
        .admission
        .acquire_operation_with_cancel(
            OperationResources::new(AdmissionKind::Ytdlp).with_default_memory(),
            &ctx.cancel,
        )
        .await?;
    let auto = req["automatic"] == true;
    let id = req["video_id"].as_str().unwrap_or_default();
    let bytes = tokio::select! {
        _=ctx.cancel.cancelled()=>return Err(MonarrError::Internal("Caption request cancelled".into())),
        body=native_caption(id,lang,auto)=>body,
    };
    let result = temp.join(format!("captions.{lang}.vtt"));
    if let Some(body) = bytes {
        use tokio::io::AsyncWriteExt;
        let mut output = tokio::fs::File::create_new(&result).await?;
        output.write_all(&body).await?;
        output.flush().await?;
    } else {
        return Err(MonarrError::Network(format!(
            "Could not fetch {lang} captions."
        )));
    }
    let source = if auto {
        "youtube_auto"
    } else {
        "youtube_creator"
    };
    if !result.is_file() {
        return Err(MonarrError::Policy(format!(
            "No {lang} captions from this source. Try another language or caption source."
        )));
    }
    if subtitle_file_revision(&file.video_path).as_deref() != req["file_revision"].as_str() {
        return Err(MonarrError::Policy(
            "Video changed while obtaining captions.".into(),
        ));
    }
    Ok((read_subtitle_bytes_bounded(&result)?, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline() -> bool {
        std::env::var_os("MONARR_TEST_CAPTIONS").is_some()
    }

    pub(super) async fn native_tracks(
        id: &str,
    ) -> Option<(reqwest::Client, Vec<(String, bool, reqwest::Url)>)> {
        if !offline() {
            return monarr_kernel::youtube::native_tracks(id).await;
        }
        let player = json!({
            "videoDetails":{"videoId":"abcdefghijk"},
            "playabilityStatus":{"status":"OK"},
            "captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[{
                "languageCode":"es","baseUrl":"https://www.youtube.com/api/timedtext?v=abcdefghijk"
            }]}}
        });
        Some((
            reqwest::Client::new(),
            monarr_kernel::youtube::tracks_from_player(id, &player)?,
        ))
    }

    pub(super) async fn native_caption(id: &str, lang: &str, auto: bool) -> Option<Vec<u8>> {
        if !offline() {
            return monarr_kernel::youtube::native_caption(id, lang, auto).await;
        }
        (id == "abcdefghijk" && lang == "es" && !auto)
            .then(|| b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHola\n\n".to_vec())
    }

    #[test]
    fn caption_languages_are_scoped_to_the_exact_video_and_format() {
        let row = json!({"id":"12345678901","subtitles":{"fr":[{"ext":"vtt","url":"secret"}],"en":[{"ext":"srt"}]},
           "automatic_captions":{"es":[{"ext":"vtt"}],"live_chat":[{"ext":"json"}]}});
        assert!(available_tracks(&row, "other").is_err());
        assert_eq!(
            available_tracks(&row, "12345678901").unwrap(),
            json!({"video_id":"12345678901","creator":["fr"],"automatic":["es"]})
        );
    }

    #[test]
    fn caption_source_must_be_unambiguous_and_cannot_be_a_url_or_command() {
        let link = vec!["abcdef_1234".to_owned()];
        assert_eq!(video_id(&link, "").unwrap(), "abcdef_1234");
        assert!(video_id(&link, "another-123").is_err());
        assert!(video_id(&[], "").is_err());
        assert!(video_id(&[], "../bad/link").is_err());
        assert!(video_id(&[link[0].clone(), "another-123".into()], &link[0]).is_err());
        assert!(check_language("en").is_ok());
        assert!(check_language("jw").unwrap() == "jv");
        assert!(check_language("en,all").is_err());
    }
}
