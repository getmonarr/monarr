//! Explicit caption jobs. Each video has its own revision, claim and output.
use super::*;
use monarr_kernel::admission::OperationResources;
use monarr_probe::decode::{
    installed_speech_models, speech_checkpoint, speech_directory, speech_memory_mib,
};
use std::process::Stdio;
use tokio::process::Command;

pub(super) mod series;
pub(crate) use series::pending;
pub use series::transcribe_show;

const MIB: u64 = 1024 * 1024;
pub(super) static ONE_TRANSCRIPT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn binary(key: &str, name: &str) -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    const SEARCH_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];
    #[cfg(not(target_os = "macos"))]
    const SEARCH_DIRS: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin"];

    let located = if let Some(path) = std::env::var_os(key) {
        Some(PathBuf::from(path))
    } else {
        SEARCH_DIRS
            .iter()
            .map(|root| Path::new(root).join(name))
            .find(|p| p.is_file())
    };
    located
        .filter(|p| p.is_absolute() && p.is_file())
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "Install {name} on the server or set {key} to its full path."
            ))
        })
}

fn model_file(model: &str) -> Result<(PathBuf, u64)> {
    let memory = speech_memory_mib(model)
        .ok_or_else(|| MonarrError::Parse("Choose a supported Whisper model.".into()))?;
    let dir = speech_directory(cfg!(feature = "native-speech"))
        .map_err(|why| MonarrError::Config(why.into()))?;
    let path = speech_checkpoint(&dir, model)
        .map_err(|why| MonarrError::Policy(format!("{model}: {why}")))?;
    Ok((path, memory))
}

pub fn capabilities() -> Value {
    let directory = speech_directory(cfg!(feature = "native-speech"));
    let models = directory
        .as_ref()
        .map(|dir| installed_speech_models(dir))
        .unwrap_or_default();
    let issue = if models.is_empty() {
        Some(directory.err().unwrap_or(
            "No supported multilingual APR v2 or GGML weights found. Check model names, permissions and headers in MONARR_WHISPER_MODELS.",
        ))
    } else {
        None
    };
    json!({"youtube":true,
      "whisper":!models.is_empty(),
      "models":models,
      "whisper_issue":issue})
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

// Whisper uses a legacy Javanese code and one token for Norwegian and
// Bokmål. Only the worker gets these spellings. Keep the canonical language
// for sidecar names, track records and existing-subtitle checks.
#[cfg(feature = "native-speech")]
fn whisper_language(lang: &str) -> Result<String> {
    let canonical = normalize_lang_code(lang);
    let code = match canonical.as_str() {
        "jv" => "jw",
        "nb" => "no",
        other => other,
    };
    if whisper_apr::tokenizer::special_tokens::language_token(code).is_none() {
        return Err(MonarrError::Parse(format!(
            "Local transcription does not support {lang}. Choose another spoken language."
        )));
    }
    Ok(code.to_owned())
}

#[cfg(not(feature = "native-speech"))]
fn whisper_language(_: &str) -> Result<String> {
    Err(MonarrError::Config(
        monarr_probe::decode::SPEECH_BUILD_REQUIRED.into(),
    ))
}

fn transcription_options(req: &Value) -> Result<(&str, u64)> {
    let name = req
        .get("model")
        .map_or(Some("base"), Value::as_str)
        .ok_or_else(|| MonarrError::Parse("Choose a supported Whisper model.".into()))?;
    let track = req
        .get("audio_track")
        .map_or(Some(1), Value::as_u64)
        .ok_or_else(|| MonarrError::Parse("Choose an audio track from 1 to 64.".into()))?;
    Ok((name, track))
}

fn check_whisper(name: &str, track: u64, lang: &str) -> Result<()> {
    whisper_language(lang)?;
    model_file(name)?;
    if !(1..=64).contains(&track) {
        return Err(MonarrError::Parse(
            "Choose an audio track from 1 to 64.".into(),
        ));
    }
    Ok(())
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
    db.with_conn(move|conn|{
        let mut stmt=conn.prepare("SELECT v.media_file_id, v.video_id FROM youtube_videos v JOIN media_files f ON f.id=v.media_file_id WHERE f.catalog_item_id=?1 AND f.superseded=0").map_err(|e|MonarrError::Database(e.to_string()))?;
        let rows=stmt.query_map([item], |row| Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?))).map_err(|e|MonarrError::Database(e.to_string()))?;
        let mut out=std::collections::HashMap::<String,Vec<String>>::new();
        for row in rows {
            let (id,video)=row.map_err(|e|MonarrError::Database(e.to_string()))?;
            out.entry(id).or_default().push(video);
        }
        Ok(out)
    }).await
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
    matches!(
        req["action"].as_str(),
        Some("youtube_captions" | "transcribe_audio")
    )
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
        Some("transcribe_audio") => {
            let (name, track) = transcription_options(req)?;
            check_whisper(name, track, &canonical)?;
            out["language"] = json!(canonical);
            out["audio_track"] = json!(track);
            out["model"] = json!(name);
        }
        _ => return Err(MonarrError::Parse("Invalid caption action.".into())),
    }
    Ok(out)
}

fn configure(cmd: &mut Command, dir: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    const SAFE_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";
    #[cfg(not(target_os = "macos"))]
    const SAFE_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .env("HOME", dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if cmd.as_std().get_args().next() == Some(std::ffi::OsStr::new("speech-worker")) {
        // Rayon partitions each matrix. Keep macOS from spawning another
        // pool per partition, so the two-worker CPU budget is respected.
        cmd.env("RAYON_NUM_THREADS", "2")
            .env("VECLIB_MAXIMUM_THREADS", "1");
        let backend = monarr_probe::decode::speech_backend()
            .map_err(|why| MonarrError::Config(why.into()))?;
        cmd.env("MONARR_SPEECH_BACKEND", backend);
    }
    Ok(())
}

async fn run(
    ctx: &JobContext,
    dir: &Path,
    mut cmd: Command,
    phase: &str,
    seconds: u64,
) -> Result<()> {
    if !ctx.is_claim_active().await {
        return Err(MonarrError::Policy("Caption job cancelled.".into()));
    }
    ctx.update_progress(json!({"stage":phase})).await?;
    configure(&mut cmd, dir)?;
    cmd.stdout(Stdio::null());
    let status = tokio::select! {
        _=ctx.cancel.cancelled()=>return Err(MonarrError::Policy("Caption job cancelled.".into())),
        status=tokio::time::timeout(Duration::from_secs(seconds),cmd.status())=>status.map_err(|_|MonarrError::Policy(format!("{phase} timed out.")))??,
    };
    if !status.success() {
        if phase == "Transcribing speech" {
            return Err(MonarrError::Policy(
                "Local transcription failed. Check the multilingual model, audio, language and available memory. No subtitle was published.".into(),
            ));
        }
        return Err(MonarrError::Policy(format!(
            "{phase} failed. Check the selected source, language and server tools."
        )));
    }
    Ok(())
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
    let (result, source) = if req["action"] == "transcribe_audio" {
        let (model, mb) = model_file(req["model"].as_str().unwrap_or_default())?;
        let resources = OperationResources::new(AdmissionKind::SubtitleOcrOrTranscode)
            .with_default_memory()
            .with_scratch(temp, 512 * MIB)
            .with_child_process("local subtitles");
        let _lease = ctx
            .admission
            .acquire_operation_with_cancel(resources, &ctx.cancel)
            .await?;
        let _worker = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(MonarrError::Policy("Caption job cancelled.".into())),
            guard = monarr_probe::decode::SPEECH_WORKER.lock() => guard,
        };
        monarr_kernel::memory::check_model_headroom(mb)?;
        if !ctx.is_claim_active().await {
            return Err(MonarrError::Policy("Caption job cancelled.".into()));
        }
        ctx.update_progress(json!({"stage":"Extracting audio"}))
            .await?;
        let input = file.video_path.clone();
        let track = req["audio_track"].as_u64().unwrap_or(1) as usize - 1;
        let mut staged = tempfile::NamedTempFile::new_in(temp)?;
        let cancel = ctx.cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        let task = tokio::task::spawn_blocking(move || {
            monarr_probe::decode::speech_wav(input.as_ref(), track, staged.as_file_mut(), || {
                cancel.is_cancelled()
            })
            .map(|_| staged)
        });
        let native = tokio::time::timeout(Duration::from_secs(900), task)
            .await
            .map_err(|_| MonarrError::Policy("Audio extraction timed out.".into()))?
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        if ctx.cancel.is_cancelled() {
            return Err(MonarrError::Policy("Caption job cancelled.".into()));
        }
        if let Ok(staged) = native {
            staged
                .persist_noclobber(temp.join("speech.wav"))
                .map_err(|e| e.error)?;
        } else {
            let mut audio = Command::new(binary("MONARR_CAPTION_FFMPEG", "ffmpeg")?);
            audio
                .args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-protocol_whitelist",
                    "file,pipe",
                    "-i",
                ])
                .arg(&file.video_path)
                .arg("-map")
                .arg(format!(
                    "0:a:{}",
                    req["audio_track"].as_u64().unwrap_or(1) - 1
                ))
                .args([
                    "-ac",
                    "1",
                    "-ar",
                    "16000",
                    "-c:a",
                    "pcm_s16le",
                    "-fs",
                    "536870912",
                    "speech.wav",
                ]);
            run(ctx, temp, audio, "Extracting audio", 900).await?;
        }
        if std::fs::metadata(temp.join("speech.wav"))?.len() >= 511 * MIB {
            return Err(MonarrError::Policy(
                "Audio is too long for a single transcription.".into(),
            ));
        }
        monarr_kernel::memory::check_model_headroom(mb)?;
        let mut whisper = Command::new(std::env::current_exe()?);
        whisper
            .arg("speech-worker")
            .arg(&model)
            .arg(whisper_language(lang)?);
        #[cfg(test)]
        tests::fixture_worker(&mut whisper);
        run(ctx, temp, whisper, "Transcribing speech", 14400).await?;
        (temp.join("captions.srt"), "whisper")
    } else {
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
        if let Some(body) = bytes {
            use tokio::io::AsyncWriteExt;
            let mut output =
                tokio::fs::File::create_new(temp.join(format!("captions.{lang}.vtt"))).await?;
            output.write_all(&body).await?;
            output.flush().await?;
        } else {
            return Err(MonarrError::Network(format!(
                "Could not fetch {lang} captions."
            )));
        }
        (
            temp.join(format!("captions.{lang}.vtt")),
            if auto {
                "youtube_auto"
            } else {
                "youtube_creator"
            },
        )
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

    // Child tests exercise real job dispatch, revision and publication checks
    // with an offline player response and a private test worker.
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

    pub(super) fn fixture_worker(worker: &mut Command) {
        if offline() {
            let args = worker.as_std().get_args().collect::<Vec<_>>();
            assert_eq!(args[0], "speech-worker");
            assert!(Path::new(args[1]).ends_with("ggml-base.bin"));
            assert_eq!(args[2], "fr");
            *worker = Command::new(std::env::current_exe().unwrap());
            worker.args([
                "--exact",
                "postprocess::captions::tests::private_caption_worker",
                "--ignored",
            ]);
        }
    }

    #[test]
    #[ignore = "invoked by the isolated caption job fixture"]
    fn private_caption_worker() {
        assert_eq!(std::fs::read("speech.wav").unwrap(), b"decoded\n");
        std::fs::write(
            "captions.srt",
            b"1\n00:00:01,000 --> 00:00:02,000\nBonjour\n\n",
        )
        .unwrap();
    }

    #[test]
    fn transcription_defaults_apply_only_to_omitted_options() {
        assert_eq!(transcription_options(&json!({})).unwrap(), ("base", 1));
        assert_eq!(
            transcription_options(&json!({"model":"tiny","audio_track":2})).unwrap(),
            ("tiny", 2)
        );
        for value in [json!(-1), json!(1.5), json!("2"), Value::Null] {
            assert!(transcription_options(&json!({"audio_track": value})).is_err());
        }
        for value in [json!(42), json!(false), Value::Null] {
            assert!(transcription_options(&json!({"model": value})).is_err());
        }
    }

    #[test]
    fn queued_caption_aliases_share_one_sidecar() {
        let db = monarr_db::rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE postprocess_jobs
               (media_file_id,catalog_item_id,module_id,dry_run,status,detail_json);
               INSERT INTO postprocess_jobs VALUES
               ('a','show','subtitles',0,'queued','{"action":"transcribe_audio","language":"jw"}'),
               ('b','show','subtitles',0,'running','{"action":"youtube_captions","language":"jv"}');"#,
        )
        .unwrap();
        assert_eq!(check_language("jw").unwrap(), "jv");
        for code in ["jw", "jv"] {
            assert_eq!(pending(&db, "show", code).unwrap().len(), 2);
        }
        assert!(pending(&db, "show", "en").unwrap().is_empty());
    }

    #[cfg(feature = "native-speech")]
    #[test]
    fn transcription_languages_match_worker_tokens_only_for_local_speech() {
        assert_eq!(whisper_language("en").unwrap(), "en");
        assert_eq!(whisper_language("jv").unwrap(), "jw");
        assert_eq!(whisper_language("nb").unwrap(), "no");
        assert_eq!(whisper_language("nn").unwrap(), "nn");
        assert!(check_language("ga").is_ok());
        assert!(whisper_language("ga").is_err());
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
        assert!(check_language("en,all").is_err());
        assert!(model_file("../../foo").is_err());
    }
}
