//! Explicit caption jobs. Each video has its own revision, claim and output.
use super::*;
use monarr_kernel::admission::OperationResources;

pub(super) mod series;
pub(crate) use series::pending;
pub use series::transcribe_show;

const MIB: u64 = 1024 * 1024;
const MODELS: &[(&str, u64)] = &[
    ("base", 640),
    ("small", 1280),
    ("large-v3-turbo-q5_0", 2048),
    ("large-v3-q5_0", 3072),
    ("large-v3", 5120),
];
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
    let (_, mb) = MODELS
        .iter()
        .find(|(key, _)| *key == model)
        .ok_or_else(|| MonarrError::Parse("Choose a supported Whisper model.".into()))?;
    let file = std::env::var_os("MONARR_WHISPER_MODELS")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(format!("ggml-{model}.bin")))
        .filter(|p| p.is_file())
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "Set MONARR_WHISPER_MODELS to the folder containing ggml-{model}.bin."
            ))
        })?;
    Ok((file, *mb))
}

pub fn capabilities() -> Value {
    let models: Vec<_> = MODELS
        .iter()
        .filter(|(k, _)| model_file(k).is_ok())
        .map(|(k, _)| k)
        .collect();
    json!({"youtube":binary("MONARR_CAPTION_YTDLP","yt-dlp").is_ok(),
      "whisper":binary("MONARR_WHISPER_CLI","whisper-cli").is_ok() && binary("MONARR_CAPTION_FFMPEG","ffmpeg").is_ok() && !models.is_empty(),
      "models":models})
}

fn check_language(s: &str) -> Result<()> {
    if s.len() != 2
        || !s.bytes().all(|c| c.is_ascii_lowercase())
        || crate::subtitle_language_name(s).is_none()
    {
        return Err(MonarrError::Parse(
            "Choose a two-letter language code, such as en or es.".into(),
        ));
    }
    Ok(())
}

fn check_whisper(name: &str, track: u64) -> Result<()> {
    model_file(name)?;
    binary("MONARR_WHISPER_CLI", "whisper-cli")?;
    binary("MONARR_CAPTION_FFMPEG", "ffmpeg")?;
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

/// Only return language codes. The raw extractor response contains temporary signed URLs.
pub async fn languages(
    db: &Database,
    admission: &SharedAdmissionController,
    item: &str,
    fid: &str,
    req: &Value,
) -> Result<Value> {
    use tokio::io::AsyncReadExt;
    db.verified_media_file(fid)
        .await?
        .filter(|file| file.catalog_item_id == item)
        .ok_or_else(|| MonarrError::NotFound("No verified video for this title.".into()))?;
    let ids = links(db, item).await?.remove(fid).unwrap_or_default();
    let id = video_id(&ids, req["video_id"].as_str().unwrap_or("").trim())?;
    let bin = binary("MONARR_CAPTION_YTDLP", "yt-dlp")?;
    let _lease = admission
        .acquire_operation(
            OperationResources::new(AdmissionKind::Ytdlp)
                .with_default_memory()
                .with_child_process("caption languages"),
        )
        .await?;
    let dir = tempfile::tempdir()?;
    let mut cmd = Command::new(bin);
    cmd.args([
        "--ignore-config",
        "--skip-download",
        "--no-playlist",
        "--no-cache-dir",
        "--extractor-args",
        "youtube:skip=translated_subs",
        "--dump-single-json",
        "--",
    ])
    .arg(format!("https://www.youtube.com/watch?v={id}"))
    .stdout(Stdio::piped());
    configure(&mut cmd, dir.path());
    let mut child = cmd.spawn()?;
    let mut pipe = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Internal("No caption response.".into()))?
        .take(8 * 1024 * 1024);
    let mut bytes = vec![];
    let limited = async {
        pipe.read_to_end(&mut bytes).await?;
        if pipe.limit() == 0 || !child.wait().await?.success() {
            return Err(MonarrError::Policy(
                "Could not read YouTube captions. Check this video or try later.".into(),
            ));
        }
        let info: Value = serde_json::from_slice(&bytes).map_err(|_| {
            MonarrError::Parse("Could not read YouTube language information.".into())
        })?;
        available_tracks(&info, id)
    };
    tokio::time::timeout(Duration::from_secs(30), limited)
        .await
        .map_err(|_| MonarrError::Network("YouTube did not respond in time.".into()))?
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
    check_language(lang)?;
    if discover_all_sidecars(&file.path).iter().any(|s| {
        !s.forced
            && s.language
                .as_deref()
                .is_some_and(|l| normalize_lang_code(l) == lang)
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
            binary("MONARR_CAPTION_YTDLP", "yt-dlp")?;
            out["video_id"] = json!(video);
            out["automatic"] = json!(req["automatic"].as_bool().unwrap_or(false));
        }
        Some("transcribe_audio") => {
            let name = req["model"].as_str().unwrap_or("base");
            let track = req["audio_track"].as_u64().unwrap_or(1);
            check_whisper(name, track)?;
            out["audio_track"] = json!(track);
            out["model"] = json!(name);
        }
        _ => return Err(MonarrError::Parse("Invalid caption action.".into())),
    }
    Ok(out)
}

fn check_headroom(required_mib: u64) -> Result<()> {
    // Keep room for other services. The host and this process's cgroup can have different limits.
    let cg = monarr_kernel::memory::cgroup_diagnostics();
    let container = cg["limit_bytes"]
        .as_u64()
        .zip(cg["usage_bytes"].as_u64())
        .map(|(max, used)| max.saturating_sub(used) / MIB);
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("MemAvailable:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        })
        .map(|kb| kb / 1024);
    if let Some(free) = host.into_iter().chain(container).min() {
        if free < required_mib + 512 {
            return Err(MonarrError::Policy(format!("Only {free} MiB available. This model needs about {required_mib} MiB plus 512 MiB free. Choose a smaller model or try later.")));
        }
    }
    Ok(())
}

fn configure(cmd: &mut Command, dir: &Path) {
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
    configure(&mut cmd, dir);
    cmd.stdout(Stdio::null());
    let status = tokio::select! {
        _=ctx.cancel.cancelled()=>return Err(MonarrError::Policy("Caption job cancelled.".into())),
        status=tokio::time::timeout(Duration::from_secs(seconds),cmd.status())=>status.map_err(|_|MonarrError::Policy(format!("{phase} timed out.")))??,
    };
    if !status.success() {
        return Err(MonarrError::Policy(format!(
            "{phase} failed. Check the selected source, language and server tools."
        )));
    }
    Ok(())
}

fn youtube_command(bin: &Path, id: &str, lang: &str, automatic: bool) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args([
        "--ignore-config",
        "--no-playlist",
        "--skip-download",
        "--extractor-args",
        "youtube:skip=translated_subs",
        "--no-cache-dir",
        "--no-progress",
        "--retries",
        "1",
        "--extractor-retries",
        "1",
        if automatic {
            "--write-auto-subs"
        } else {
            "--write-subs"
        },
        "--sub-langs",
        lang,
        "--sub-format",
        "vtt",
        "-o",
        "captions.%(ext)s",
        "--",
    ])
    .arg(format!("https://www.youtube.com/watch?v={id}"));
    cmd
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
        check_headroom(mb)?;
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
        if std::fs::metadata(temp.join("speech.wav"))?.len() >= 511 * MIB {
            return Err(MonarrError::Policy(
                "Audio is too long for a single transcription.".into(),
            ));
        }
        check_headroom(mb)?;
        let mut whisper = Command::new(binary("MONARR_WHISPER_CLI", "whisper-cli")?);
        whisper.arg("-m").arg(model).args([
            "-f",
            "speech.wav",
            "-l",
            lang,
            "-t",
            "4",
            "-osrt",
            "-of",
            "captions",
        ]);
        run(ctx, temp, whisper, "Transcribing speech", 14400).await?;
        (temp.join("captions.srt"), "whisper")
    } else {
        let _lease = ctx
            .admission
            .acquire_operation_with_cancel(
                OperationResources::new(AdmissionKind::Ytdlp)
                    .with_default_memory()
                    .with_child_process("YouTube captions"),
                &ctx.cancel,
            )
            .await?;
        let auto = req["automatic"] == true;
        let cmd = youtube_command(
            &binary("MONARR_CAPTION_YTDLP", "yt-dlp")?,
            req["video_id"].as_str().unwrap_or_default(),
            lang,
            auto,
        );
        run(ctx, temp, cmd, "Fetching YouTube captions", 150).await?;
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
        for auto in [true, false] {
            let cmd = youtube_command(Path::new("yt-dlp"), &link[0], "en", auto);
            let has = |flag: &str| cmd.as_std().get_args().any(|a| a == flag);
            assert!(has("--skip-download") && has("--ignore-config"));
            assert_eq!(has("--write-auto-subs"), auto);
            assert_eq!(has("--write-subs"), !auto);
        }
    }
}
