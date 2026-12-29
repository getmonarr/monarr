//! Cross-path exclusion for TV episodes, manual grabs and the feed worker.
//! The exclusive DB has one writer process. The in-memory claim bridges the
//! gap before the first durable publication receipt exists, including waits
//! for the shared download semaphore. Cancellation releases both keys.

use super::*;
use monarr_core::CatalogNodeKind;

// ISO 639-1 with the ISO 639-2 bibliographic and terminologic tags used in
// media containers. Same offline code pairs as monarr-postprocess's subtitle
// catalog. The feeds-only build does not depend on that crate.
const LANGUAGE_CODES: &str = "
aa:aar ab:abk ae:ave af:afr ak:aka am:amh an:arg ar:ara as:asm av:ava ay:aym az:aze ba:bak
be:bel bg:bul bi:bis bm:bam bn:ben bo:tib:bod br:bre bs:bos ca:cat ce:che ch:cha co:cos
cr:cre cs:cze:ces cu:chu cv:chv cy:wel:cym da:dan de:ger:deu dv:div dz:dzo ee:ewe el:gre:ell
en:eng eo:epo es:spa et:est eu:baq:eus fa:per:fas ff:ful fi:fin fj:fij fo:fao fr:fre:fra
fy:fry ga:gle gd:gla gl:glg gn:grn gu:guj gv:glv ha:hau he:heb hi:hin ho:hmo hr:hrv ht:hat
hu:hun hy:arm:hye hz:her ia:ina id:ind ie:ile ig:ibo ii:iii ik:ipk io:ido is:ice:isl it:ita
iu:iku ja:jpn jv:jav ka:geo:kat kg:kon ki:kik kj:kua kk:kaz kl:kal km:khm kn:kan ko:kor
kr:kau ks:kas ku:kur kv:kom kw:cor ky:kir la:lat lb:ltz lg:lug li:lim ln:lin lo:lao lt:lit
lu:lub lv:lav mg:mlg mh:mah mi:mao:mri mk:mac:mkd ml:mal mn:mon mr:mar ms:may:msa mt:mlt
my:bur:mya na:nau nb:nob nd:nde ne:nep ng:ndo nl:dut:nld nn:nno no:nor nr:nbl nv:nav ny:nya
oc:oci oj:oji om:orm or:ori os:oss pa:pan pi:pli pl:pol ps:pus pt:por qu:que rm:roh rn:run
ro:rum:ron ru:rus rw:kin sa:san sc:srd sd:snd se:sme sg:sag si:sin sk:slo:slk sl:slv sm:smo
sn:sna so:som sq:alb:sqi sr:srp ss:ssw st:sot su:sun sv:swe sw:swa ta:tam te:tel tg:tgk
th:tha ti:tir tk:tuk tl:tgl tn:tsn to:ton tr:tur ts:tso tt:tat tw:twi ty:tah ug:uig uk:ukr
ur:urd uz:uzb ve:ven vi:vie vo:vol wa:wln wo:wol xh:xho yi:yid yo:yor za:zha zh:chi:zho
zu:zul
";

pub(super) fn audio_codes(code: &str) -> Option<&'static str> {
    LANGUAGE_CODES.split_ascii_whitespace().find(|entry| {
        entry
            .split(':')
            .any(|alias| alias.eq_ignore_ascii_case(code))
    })
}

pub(super) fn normalize_audio_language(code: &str) -> Option<&'static str> {
    audio_codes(code)?.split(':').next()
}

pub(super) fn supported_audio_language(code: &str) -> bool {
    normalize_audio_language(code) == Some(code)
}

// Keep yt-dlp selectors and ffprobe checks on the same exact language tags.
// Never treat a partial match, metadata from a subtitle, or "und" as proof.
fn audio_tags(code: &str) -> impl Iterator<Item = &'static str> {
    let locales: &[&str] = match code {
        "ru" => &["ru-RU"],
        "en" => &["en-US", "en-GB", "en-CA", "en-AU", "en-IN"],
        "es" => &["es-ES", "es-419", "es-MX", "es-US"],
        "pt" => &["pt-BR", "pt-PT"],
        "fr" => &["fr-FR", "fr-CA"],
        "de" => &["de-DE", "de-AT", "de-CH"],
        "zh" => &["zh-CN", "zh-TW", "zh-Hans", "zh-Hant"],
        "ar" => &["ar-SA", "ar-EG"],
        "hi" => &["hi-IN"],
        "it" => &["it-IT"],
        "uk" => &["uk-UA"],
        "ja" => &["ja-JP"],
        "ko" => &["ko-KR"],
        "nl" => &["nl-NL"],
        "tr" => &["tr-TR"],
        _ => &[],
    };
    audio_codes(code)
        .into_iter()
        .flat_map(|entry| entry.split(':'))
        .chain(locales.iter().copied())
}

/// A scheduled grab is bound to its verified uploader and source of authority.
/// Store this with pending media so restart cannot drop the audio requirement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum MonitoredSource {
    Manual {
        channel_id: String,
    },
    Automatic {
        channel_id: String,
        language: String,
    },
}

impl MonitoredSource {
    pub(super) fn channel_id(&self) -> &str {
        match self {
            Self::Manual { channel_id } | Self::Automatic { channel_id, .. } => channel_id,
        }
    }

    pub(super) fn matches_request(&self, expected: Option<(&str, &str)>) -> bool {
        match self {
            Self::Manual { .. } => expected.is_none(),
            Self::Automatic {
                channel_id,
                language,
            } => expected == Some((channel_id.as_str(), language.as_str())),
        }
    }

    pub(super) async fn recheck(&self, engine: &YouTubeEngine, item: &CatalogItem) -> Result<()> {
        let changed = || {
            MonarrError::Policy(
                "The selected YouTube channel or audio language changed. Search again.".into(),
            )
        };
        let current = engine
            .db
            .get_catalog_item(&item.id)
            .await?
            .ok_or_else(changed)?;
        if current.kind != MediaKind::Tv
            || current.title != item.title
            || current.root_path != item.root_path
            || !is_valid_channel_id(self.channel_id())
        {
            return Err(changed());
        }
        let valid = match self {
            Self::Manual { channel_id } => {
                let ids = engine.db.list_external_ids(&current.id).await?;
                official_channels(&current, &ids)?.contains(channel_id)
            }
            Self::Automatic {
                channel_id,
                language,
            } => {
                supported_audio_language(language)
                    && engine.automatic_link(&current).await?.is_some_and(|link| {
                        link.channel_id == *channel_id && link.language == *language
                    })
            }
        };
        if !valid {
            return Err(changed());
        }
        Ok(())
    }
}

pub(super) fn required_audio<'a>(
    item: &CatalogItem,
    source: Option<&'a MonitoredSource>,
) -> Result<Option<&'a str>> {
    let edition = discovery::identity::split_locale(&item.title).1;
    if let Some(MonitoredSource::Automatic { language, .. }) = source {
        if item.kind != MediaKind::Tv
            || !supported_audio_language(language)
            || edition.as_deref().is_some_and(|code| code != language)
        {
            return Err(MonarrError::Policy(
                "Invalid YouTube edition language.".into(),
            ));
        }
        return Ok(Some(language));
    }
    // Explicit/manual links retain their existing audio policy.
    Ok((item.kind == MediaKind::Tv && edition.as_deref() == Some("ru")).then_some("ru"))
}

/// Preserve the existing quality and codec filters. Each alternative
/// must end in an audio-only stream or a muxed stream. An arbitrary
/// custom expression could bind the language filter to the wrong track.
#[cfg(test)]
pub(super) fn require_audio(args: &mut Vec<String>, code: &str) -> Result<()> {
    select_audio(args, code, false)
}

/// Some legacy uploads expose exactly the wrong language tag. The normal
/// selector always wins. Staging another rendition is only useful if speech
/// will be verified independently before the file can enter the library.
#[cfg(test)]
pub(super) fn select_audio(args: &mut Vec<String>, code: &str, verify_speech: bool) -> Result<()> {
    let unsupported = || {
        MonarrError::Policy(
            "Language selection requires a supported video and audio format selector.".into(),
        )
    };
    if !supported_audio_language(code) {
        return Err(unsupported());
    }
    let index = args
        .iter()
        .position(|arg| arg == "-f")
        .ok_or_else(unsupported)?
        + 1;
    let selector = args.get(index).ok_or_else(unsupported)?;
    let supported = Regex::new(
        r"^(?:(?:bestvideo|bv)(?:\[[^\[\]]+\])*\+(?:bestaudio|ba)|best|b)(?:\[[^\[\]]+\])*$",
    )
    .expect("valid audio selector pattern");
    let mut choices = Vec::new();
    for branch in selector.split('/') {
        if !supported.is_match(branch) {
            return Err(unsupported());
        }
        for lang in audio_tags(code) {
            choices.push(format!("{branch}[language={lang}]"));
        }
        choices.push(format!("{branch}[language={code}-orig]"));
    }
    if verify_speech && code == "ru" {
        choices.push(selector.clone());
    }
    args[index] = choices.join("/");
    // Have yt-dlp carry the selected format metadata into the output.
    // Do not force a language tag onto bytes of unknown origin.
    args.insert(0, "--embed-metadata".into());
    Ok(())
}

pub(super) fn matching_audio_only(probe: &Value, code: &str) -> bool {
    let Some(streams) = probe["streams"].as_array() else {
        return false;
    };
    let mut audio = streams
        .iter()
        .filter(|stream| stream["codec_type"] == "audio");
    let Some(track) = audio.next() else {
        return false;
    };
    audio.next().is_none()
        && track["tags"]["language"]
            .as_str()
            .is_some_and(|tag| audio_tags(code).any(|lang| tag.eq_ignore_ascii_case(lang)))
        && streams.iter().any(|stream| {
            stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1
        })
}

pub(super) async fn verify_audio(ffmpeg: &str, path: &Path, code: &str) -> Result<()> {
    let bin = Path::new(ffmpeg).with_file_name("ffprobe");
    let unavailable = || MonarrError::Policy(format!("Could not verify the {code} audio track."));
    let output = monarr_probe::ffprobe(&bin, path, monarr_probe::Profile::Metadata)
        .await
        .map_err(|_| unavailable())?;
    if !output.status.success() {
        return Err(unavailable());
    }
    if !matching_audio_only(
        &serde_json::from_slice(&output.stdout).map_err(|_| unavailable())?,
        code,
    ) {
        return Err(MonarrError::Policy(format!(
            "The selected episode must have video and exactly one {code} audio track."
        )));
    }
    Ok(())
}

#[derive(Default, Clone)]
pub(super) struct Claims(Arc<Mutex<HashSet<String>>>);

pub(super) struct Claim {
    claims: Claims,
    keys: Vec<String>,
}

impl Claims {
    pub(super) fn acquire(&self, video: &str, node: Option<&str>) -> Result<Option<Claim>> {
        let mut keys = vec![format!("video:{video}")];
        if let Some(id) = node {
            keys.push(format!("episode:{id}"));
        }
        let mut active = self
            .0
            .lock()
            .map_err(|_| MonarrError::Internal("YouTube acquisition lock poisoned".into()))?;
        if keys.iter().any(|key| active.contains(key)) {
            return Ok(None);
        }
        active.extend(keys.iter().cloned());
        Ok(Some(Claim {
            claims: self.clone(),
            keys,
        }))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Ok(mut active) = self.claims.0.lock() {
            for key in &self.keys {
                active.remove(key);
            }
        }
    }
}

impl YouTubeEngine {
    /// Called only after local reconciliation and official source selection.
    pub async fn grab_monitored_episode(
        &self,
        item_id: &str,
        node_id: &str,
        video_url: &str,
    ) -> Result<Value> {
        self.grab_wanted_with_check(item_id, Some(node_id), video_url, true, || {
            std::future::ready(Ok(()))
        })
        .await
    }

    /// Refresh the series and episode after any wait for admission. A change to
    /// identity, numbering or air date invalidates the scheduler's selection.
    pub(super) async fn check_monitored_target(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
    ) -> Result<()> {
        let held = || {
            MonarrError::Policy(
                "The selected episode is no longer monitored, released and missing.".into(),
            )
        };
        let node = node.ok_or_else(held)?;
        let current = self.db.get_catalog_item(&item.id).await?.ok_or_else(held)?;
        if current.kind != MediaKind::Tv
            || !current.monitored
            || matches!(current.status.as_str(), "retired" | "unmonitored")
            || current.root_path != item.root_path
            || current.title != item.title
        {
            return Err(held());
        }
        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let ep = nodes.iter().find(|n| n.id == node.id).ok_or_else(held)?;
        if ep.node_kind != CatalogNodeKind::Episode
            || !ep.monitored
            || ep.air_or_release_at.is_none_or(|at| at > Utc::now())
            || !matches!(ep.status, NodeStatus::Wanted | NodeStatus::Missing)
            || ep.title != node.title
            || ep.index_number.is_none()
            || ep.secondary_index.is_none()
            || ep.index_number != node.index_number
            || ep.secondary_index != node.secondary_index
            || ep.air_or_release_at != node.air_or_release_at
            || ep.domain_meta["absolute_episode_number"]
                != node.domain_meta["absolute_episode_number"]
            || ep.domain_meta["runtime"] != node.domain_meta["runtime"]
            || ep.domain_meta["edition_upload"] != node.domain_meta["edition_upload"]
            || !ep.domain_meta["dated_tv_file_id"].is_null()
            || !ep.domain_meta["episode_file_id"].is_null()
            || ep.parent_node_id.as_ref().is_some_and(|id| {
                !nodes.iter().any(|n| {
                    &n.id == id
                        && n.monitored
                        && matches!(
                            n.node_kind,
                            CatalogNodeKind::Season | CatalogNodeKind::Special
                        )
                        && n.status != NodeStatus::Unmonitored
                })
            })
        {
            return Err(held());
        }
        // Include pending submissions, protected files and reservations under
        // alternate catalog IDs. Unknown transfer scope holds the whole series.
        let owner = item.id.clone();
        let target = ep.id.clone();
        let blocked = self
            .db
            .with_conn(move |conn| {
                use monarr_db::video_reservations::{tv_acquisition_blocked, VideoReservations};
                let local = VideoReservations::read(conn, &owner)?.tv_nodes();
                if local.is_none_or(|ids| ids.contains(&target)) {
                    return Ok(true);
                }
                tv_acquisition_blocked(conn, &owner, std::slice::from_ref(&target))
            })
            .await?;
        if blocked {
            return Err(MonarrError::Policy(
                "This episode has a pending transfer or conflicting library match.".into(),
            ));
        }
        Ok(())
    }

    /// Also check unbound legacy files (exact, case-sensitive YouTube ID)
    /// and outstanding receipts in *other* staging directories. The caller
    /// first attempts recovery of its own staging directory.
    pub(super) async fn already_owned(&self, video: &str, node: Option<&str>) -> Result<bool> {
        let video = video.to_owned();
        let node = node.map(str::to_owned);
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS (
                    SELECT 1 FROM media_files
                    WHERE superseded=0 AND instr(path, '[' || ?1 || ']') > 0
                 ) OR EXISTS (
                    SELECT 1 FROM media_file_details d
                    JOIN media_files f ON f.id=d.media_file_id
                    WHERE f.superseded=0 AND d.release_group='YouTube'
                      AND instr(d.original_file_path, '[' || ?1 || ']') > 0
                 ) OR EXISTS (
                    SELECT 1 FROM kv_settings
                    WHERE key GLOB 'publication.youtube.v1.*'
                      AND (json_extract(value_json,'$.video_id')=?1
                        OR json_extract(value_json,'$.node_id')=?2)
                 ) OR (?2 IS NOT NULL AND EXISTS (
                    SELECT 1 FROM media_file_details d
                    JOIN media_files f ON f.id=d.media_file_id
                    JOIN catalog_nodes n ON n.catalog_item_id=f.catalog_item_id
                    JOIN json_each(d.node_ids_json) b
                    WHERE f.superseded=0 AND n.id=?2 AND b.value=n.id
                 ))",
                    params![video, node],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    /// Build a snapshot once per subscription poll or channel scan. A full
    /// path lookup per upload would rescan the whole library thousands of
    /// times. The worker rechecks on admission, after attempting recovery.
    pub(super) async fn feed_library_ids(&self) -> Result<HashSet<String>> {
        self.db.with_conn(|conn| {
            let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let mut stmt = conn.prepare(
                "SELECT path FROM media_files WHERE superseded=0 AND instr(path,'[')>0
                 UNION ALL
                 SELECT d.original_file_path FROM media_file_details d
                 JOIN media_files f ON f.id=d.media_file_id
                 WHERE f.superseded=0 AND d.release_group='YouTube' AND instr(d.original_file_path,'[')>0
                 UNION ALL
                 SELECT '[' || json_extract(value_json,'$.video_id') || ']' FROM kv_settings
                 WHERE key GLOB 'publication.youtube.v1.*' AND json_extract(value_json,'$.video_id') IS NOT NULL"
            ).map_err(db_error)?;
            let mut ids = HashSet::new();
            let paths = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(db_error)?;
            for path in paths {
                for segment in path.map_err(db_error)?.split('[').skip(1) {
                    if let Some((id, _)) = segment.split_once(']') {
                        if is_valid_youtube_video_id(id) {
                            ids.insert(id.to_owned());
                        }
                    }
                }
            }
            Ok(ids)
        }).await
    }

    /// Serialize queue submissions with direct TV grabs. A queued request
    /// is idempotent. Let the worker resume its own pending publication.
    pub(super) async fn claim_submission(&self, video: &str) -> Result<Option<Claim>> {
        if !is_valid_youtube_video_id(video) {
            return Ok(None);
        }
        let denied = || {
            MonarrError::Policy(
                "This YouTube video is already downloaded or being acquired.".into(),
            )
        };
        let claim = self
            .acquisition_claims
            .acquire(video, None)?
            .ok_or_else(denied)?;
        let row = self.db.get_youtube_video(video).await?;
        if row.as_ref().is_some_and(|v| v.status == "downloading") {
            return Err(denied());
        }
        if row.as_ref().is_some_and(|v| {
            v.status == "downloaded" || v.media_file_id.is_some() || v.file_path.is_some()
        }) || self.already_owned(video, None).await?
        {
            let Some(row) = row else { return Err(denied()) };
            let channel = match row.channel_id {
                Some(id) => self.db.get_youtube_channel(&id).await?,
                None => None,
            };
            let cfg = self.cfg.read().await.clone();
            let spec = self.resolve_effective_spec(&cfg, channel.as_ref()).await;
            let staging = spec.output_root.join(".staging").join(video);
            if !publication::has_pending_staging(&self.db, &staging).await? {
                return Err(denied());
            }
        }
        Ok(Some(claim))
    }

    /// Preflight for the scheduler. The actual grab takes a claim and repeats
    /// these checks after waiting, so this result is not a grant to download.
    pub async fn youtube_video_held(&self, video_id: &str) -> Result<bool> {
        if !is_valid_youtube_video_id(video_id) {
            return Err(MonarrError::Parse("Invalid YouTube video ID".into()));
        }
        if self
            .acquisition_claims
            .0
            .lock()
            .map_err(|_| MonarrError::Internal("YouTube acquisition lock poisoned".into()))?
            .contains(&format!("video:{video_id}"))
        {
            return Ok(true);
        }
        self.video_or_target_held(video_id, None).await
    }

    async fn video_or_target_held(&self, video: &str, node: Option<&str>) -> Result<bool> {
        if self.db.get_youtube_video(video).await?.is_some_and(|v| {
            matches!(v.status.as_str(), "queued" | "downloading" | "downloaded")
                || v.media_file_id.is_some()
                || v.file_path.is_some()
        }) {
            return Ok(true);
        }
        self.already_owned(video, node).await
    }

    pub(super) async fn check_wanted_duplicate(
        &self,
        video: &str,
        node: Option<&CatalogNode>,
    ) -> Result<()> {
        if node.is_some_and(|n| {
            n.node_kind == CatalogNodeKind::Episode
                && (matches!(
                    n.status,
                    NodeStatus::Available
                        | NodeStatus::Upgradeable
                        | NodeStatus::Downloading
                        | NodeStatus::Importing
                        | NodeStatus::Snatched
                ) || !n.domain_meta["dated_tv_file_id"].is_null()
                    || !n.domain_meta["episode_file_id"].is_null())
        }) || self
            .video_or_target_held(video, node.map(|n| n.id.as_str()))
            .await?
        {
            return Err(MonarrError::Policy(
                "This episode or video is already in the library, queued or being imported.".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use monarr_core::{ExternalIdRef, ExternalIdScheme};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn russian_audio_has_no_unfiltered_selector_fallback() {
        let cfg = FeedsDomainConfig::default();
        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.container = "mp4".into();
        spec.video_codec = "avc1".into();
        spec.quality = "720p".into();
        let mut args = presets::build_yt_dlp_args_from_spec(
            &cfg,
            &spec,
            "/staging/%(id)s.%(ext)s",
            "https://www.youtube.com/watch?v=verified001",
            None,
            false,
            true,
        )
        .unwrap();
        require_audio(&mut args, "ru").unwrap();
        let selector = &args[args.iter().position(|a| a == "-f").unwrap() + 1];
        assert!(selector.contains("bestvideo[height<=720][vcodec^=avc1]+bestaudio"));
        assert!(selector.contains("[language=ru-RU]"));
        assert!(selector.contains("[language=ru]"));
        assert!(selector
            .split('/')
            .all(|branch| ["ru", "ru-RU", "rus", "ru-orig"]
                .iter()
                .any(|lang| branch.ends_with(&format!("[language={lang}]")))));
        assert!(args.iter().any(|a| a == "--embed-metadata"));
        for custom in ["bv*+ba/b", "bestaudio/best", "137+140", "(bv+ba)/best"] {
            assert!(require_audio(&mut vec!["-f".into(), custom.into()], "ru").is_err());
        }
    }

    #[test]
    fn russian_audio_checks_the_output_audio_track_not_subtitles_or_cover_art() {
        let mut data = json!({"streams":[{"codec_type":"video"},
            {"codec_type":"audio"},{"codec_type":"subtitle","tags":{"language":"rus"}}]});
        assert!(!matching_audio_only(&data, "ru"));
        for tag in ["en", "eng", "und", "", "ru+en"] {
            data["streams"][1]["tags"]["language"] = json!(tag);
            assert!(!matching_audio_only(&data, "ru"));
        }
        for tag in ["ru", "ru-RU", "rus"] {
            data["streams"][1]["tags"]["language"] = json!(tag);
            assert!(matching_audio_only(&data, "ru"));
        }
        data["streams"][0]["disposition"]["attached_pic"] = json!(1);
        assert!(!matching_audio_only(&data, "ru"));
        data["streams"][0]["disposition"]["attached_pic"] = json!(0);
        data["streams"][2] = json!({"codec_type":"audio","tags":{"language":"eng"}});
        assert!(!matching_audio_only(&data, "ru"));
    }

    #[test]
    fn automatic_audio_requires_one_explicit_language_on_every_branch_and_in_media() {
        for (language, tags) in [
            ("es", ["es", "es-419", "spa"]),
            ("de", ["de-DE", "ger", "deu"]),
            ("fr", ["fr-CA", "fre", "fra"]),
            ("pt", ["pt-PT", "pt-BR", "por"]),
        ] {
            assert!(supported_audio_language(language));
            let mut args = vec!["-f".into(), "bv[height<=720]+ba/best".into()];
            require_audio(&mut args, language).unwrap();
            let selector = args.last().unwrap();
            assert!(selector
                .split('/')
                .all(|branch| branch.contains("[language=")));
            for tag in tags {
                assert!(selector.contains(&format!("[language={tag}]")));
                let probe = json!({"streams":[{"codec_type":"video"},
                    {"codec_type":"audio","tags":{"language":tag}}]});
                assert!(matching_audio_only(&probe, language));
                assert!(!matching_audio_only(&probe, "en"));
            }
        }
        assert_eq!(normalize_audio_language("FRA"), Some("fr"));
        for invalid in ["", "zz", "und", "mul", "en/best", "en-US", "eng"] {
            assert!(!supported_audio_language(invalid));
            assert!(require_audio(&mut vec!["-f".into(), "best".into()], invalid).is_err());
        }
    }

    #[test]
    fn helper_failures_distinguish_stream_limits_without_exposing_diagnostics() {
        assert_eq!(
            youtube_helper_cause("HTTP Error 403: https://private/url"),
            "HTTP Error 403: Forbidden."
        );
        assert_eq!(
            youtube_helper_cause("HTTP Error 429"),
            "HTTP Error 429: Too many requests."
        );
        assert_eq!(
            youtube_helper_cause("unexpected private data"),
            "YouTube helper failed."
        );
    }

    #[tokio::test]
    async fn automatic_receipt_waits_for_scheduler_and_reprobes_audio_on_recovery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "show".into(),
            kind: MediaKind::Tv,
            title: "Series (ES)".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("show"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;
        let episode = CatalogNode {
            id: "episode".into(),
            node_kind: CatalogNodeKind::Episode,
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "The first episode".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(&[episode]).await?;
        let staging = item.root_path.join(".staging/wanted-verified001");
        std::fs::create_dir_all(&staging)?;
        let source = staging.join("verified001.mp4");
        let destination = item.root_path.join("Season 01/episode.mp4");
        std::fs::write(&source, b"unverified bytes")?;
        let pin = MonitoredSource::Automatic {
            channel_id: "UCAAAAAAAAAAAAAAAAAAAAAA".into(),
            language: "es".into(),
        };
        publication::reserve_publication_with_source(
            &db,
            "verified001",
            &item.id,
            Some("episode"),
            &source,
            &destination,
            Some(&staging),
            &item.root_path,
            Some(&pin),
        )
        .await?;
        let probe = dir.path().join("ffprobe");
        std::fs::write(
            &probe,
            r#"#!/bin/sh
echo '{"streams":[{"codec_type":"video"},{"codec_type":"audio","tags":{"language":"eng"}}]}'
"#,
        )?;
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755))?;
        let cfg = FeedsDomainConfig {
            ffmpeg_bin: dir.path().join("ffmpeg").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());
        assert_eq!(engine.reconcile_pending_publications().await?, 0);
        assert!(matches!(
            engine.grab_wanted_video(&item.id, Some("episode"), "https://youtu.be/verified001").await,
            Err(MonarrError::Policy(reason)) if reason.contains("different YouTube source")
        ));
        let dispatch = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let lock = |_: String| dispatch.clone().lock_owned();
        let held = engine
            .recover_automatic_episodes(lock, |_, _| async {
                assert!(dispatch.try_lock().is_err());
                Err(MonarrError::Policy("held".into()))
            })
            .await?;
        assert_eq!(held, 0);
        let err = engine
            .recover_automatic_episodes(lock, |_, _| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("exactly one es audio track"),
            "{err}"
        );
        assert!(!destination.exists());
        assert!(source.exists());
        assert!(publication::has_pending_staging(&db, &staging).await?);
        Ok(())
    }

    #[tokio::test]
    async fn monitored_fallback_verifies_before_download_binds_once_and_excludes_feeds() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "show".into(),
            kind: MediaKind::Tv,
            title: "Local Test".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("show"),
            status: "wanted".into(),
            metadata_json: json!({"network":"YouTube"}),
            created_at: now,
            updated_at: now,
        };
        let auto = MonitoredSource::Automatic {
            channel_id: "UCAAAAAAAAAAAAAAAAAAAAAA".into(),
            language: "es".into(),
        };
        assert_eq!(required_audio(&item, None).unwrap(), None);
        assert_eq!(required_audio(&item, Some(&auto)).unwrap(), Some("es"));
        let mut edition = item.clone();
        edition.title.push_str(" (RU)");
        assert_eq!(required_audio(&edition, None).unwrap(), Some("ru"));
        assert!(required_audio(&edition, Some(&auto)).is_err());
        let mut episode = CatalogNode {
            id: "episode".into(),
            node_kind: CatalogNodeKind::Episode,
            catalog_item_id: item.id.clone(),
            parent_node_id: Some("specials".into()),
            index_number: Some(0),
            secondary_index: Some(1),
            title: "The first test".into(),
            monitored: true,
            air_or_release_at: Some(now + ChronoDuration::days(1)),
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut specials = CatalogNode {
            id: "specials".into(),
            node_kind: CatalogNodeKind::Special,
            parent_node_id: None,
            secondary_index: None,
            monitored: false,
            ..episode.clone()
        };
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: item.id.clone(),
            scheme: ExternalIdScheme::YouTubeChannel,
            value: "UCG2CL6EUjG8TVT1Tpl9nJdg".into(),
        })
        .await
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/youtubei/v1/player", post(|Json(req): Json<Value>| async move {
            match req["videoId"].as_str() {
                Some("native00001") => Json(json!({
                    "videoDetails": {"videoId":req["videoId"],"channelId":"UCG2CL6EUjG8TVT1Tpl9nJdg", "title":"Native", "lengthSeconds":"42"},
                    "microformat":{"playerMicroformatRenderer":{"uploadDate":"2024-02-29"}}
                })),
                Some("conflict001") => Json(json!({"videoDetails":{"videoId":"wrongID0001","channelId":"UCG2CL6EUjG8TVT1Tpl9nJdg"}})),
                _ => Json(json!({"playabilityStatus":{"status":"UNPLAYABLE"}})),
            }
        }));
        let app = app.route("/feeds/videos.xml", axum::routing::get(|| async {
            "<feed><entry><yt:videoId>verified001</yt:videoId><title>Already imported</title></entry>
             <entry><yt:videoId>nextVideo01</yt:videoId><title>New episode</title></entry></feed>"
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let helper = dir.path().join("helper");
        let log = dir.path().join("calls");
        std::fs::write(&helper, r#"#!/bin/sh
set -eu
if [ "$1" = "--version" ]; then echo "2026.12.12"; exit; fi
log="$(dirname "$0")/calls"
[ "$1" = "--ignore-config" ]
case "$*" in
  *--simulate*--skip-download*'%(.{id,channel_id,title,upload_date,duration,live_status})j'*)
    echo "lookup" >> "$log"
    case "$*" in
      *authFail001)
        while [ "$1" != "--cookies" ]; do shift; done
        grep -q synthetic "$2"
        echo "$2" > "$log-cookie"
        echo "ERROR: Sign in to confirm you're not a bot. private-secret $2" >&2
        exit 1 ;;
      *wrongOwn001) echo '{"id":"wrongOwn001","channel_id":"UC5PYHgAzJ1wLEidB58SK6Xw"}' ;;
      *) echo '{"id":"verified001","channel_id":"UCG2CL6EUjG8TVT1Tpl9nJdg","title":"The first test","duration":123,"upload_date":"20230415"}' ;;
    esac
    ;;
  *'after_move:MONARR_META|%(.{'*'verified001')
    case "$*" in
      *--write-subs*)
        echo "caption-throttle" >> "$log"
        echo "ERROR: Unable to download video subtitles for 'en': HTTP Error 429: Too Many Requests" >&2
        exit 1 ;;
    esac
    echo "download" >> "$log"
    while [ "$1" != "-o" ]; do shift; done
    echo "synthetic payload" > "$(dirname "$2")/verified001.mp4"
    echo 'MONARR_META|{"id":"verified001","title":"The first test","duration":123}'
    ;;
  *) exit 1 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = FeedsDomainConfig {
            root_path: dir.path().to_path_buf(),
            yt_dlp_bin: helper.to_string_lossy().into_owned(),
            ffmpeg_bin: String::new(),
            sleep_between_downloads_secs: 0,
            embed_subtitles: true,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default())
            .with_test_endpoints(&base, &base);
        let grab = |url| engine.grab_monitored_episode("show", "episode", url);
        // The presence of a manual link does not approve a scheduler pin.
        assert!(auto.recheck(&engine, &item).await.is_err());
        assert!(!auto.matches_request(None));
        assert!(!auto.matches_request(Some((auto.channel_id(), "ru"))));
        let url = "https://youtu.be/verified001";
        let native = engine.episode_video_details("native00001").await.unwrap();
        assert_eq!(native.1, "Native");
        assert_eq!(native.2, "20240229");
        assert_eq!(native.3, 42);
        assert!(engine.episode_video_details("conflict001").await.is_err());
        db.upsert_catalog_nodes_batch(&[specials.clone(), episode.clone()])
            .await
            .unwrap();
        assert!(matches!(grab(url).await, Err(MonarrError::Policy(_))));
        episode.air_or_release_at = Some(now - ChronoDuration::days(1));
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&episode))
            .await
            .unwrap();
        assert!(matches!(grab(url).await, Err(MonarrError::Policy(_))));
        assert!(matches!(
            engine.grab_wanted_video("show", Some("episode"), url).await,
            Err(MonarrError::Policy(_))
        ));
        specials.monitored = true;
        db.upsert_catalog_nodes_batch(&[specials]).await.unwrap();

        let claim = engine
            .acquisition_claims
            .acquire("verified001", Some("episode"))
            .unwrap()
            .unwrap();
        assert!(matches!(
            grab("https://youtu.be/different01").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            engine.grab_wanted_video("show", None, url).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(engine.youtube_video_held("verified001").await.unwrap());
        assert!(matches!(
            engine
                .grab_video_or_url(serde_json::from_value(json!({"url":url})).unwrap())
                .await,
            Err(MonarrError::Policy(_))
        ));
        drop(claim);
        assert!(!engine.youtube_video_held("verified001").await.unwrap());
        // A manual TV grab must name an episode even if the video itself
        // has never been requested. No helper or staging before admission.
        for target in [None, Some("specials")] {
            assert!(matches!(
                engine.grab_wanted_video("show", target, url).await,
                Err(MonarrError::Policy(_))
            ));
        }
        let deny_local = || std::future::ready(Err(MonarrError::Policy("local match".into())));
        for automatic in [false, true] {
            assert!(matches!(
                engine.grab_wanted_with_check("show", Some("episode"), url, automatic, deny_local).await,
                Err(MonarrError::Policy(reason)) if reason == "local match"
            ));
        }
        // A torrent reservation can precede the episode status update.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,release_title,grab_explanation_json,state,created_at,updated_at)
                 VALUES('pending',?1,'show',json_array('episode'),'Local.Test.S00E01','{}','snatched','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                ["11".repeat(20)],
            ).map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }).await.unwrap();
        assert!(matches!(grab(url).await, Err(MonarrError::Policy(_))));
        assert!(matches!(
            engine.grab_wanted_video("show", Some("episode"), url).await,
            Err(MonarrError::Policy(_))
        ));
        db.with_conn(|conn| {
            conn.execute("DELETE FROM transfer_bindings WHERE id='pending'", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(!item.root_path.join(".staging").exists());
        assert!(!log.exists());

        engine.save_cookies_txt("# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2000000000\tSID\tsynthetic\n")
            .await.unwrap();
        let err = engine
            .episode_video_details("authFail001")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Sign in to confirm"), "{err}");
        assert!(!err.contains("private-secret"));
        let cookie = std::fs::read_to_string(dir.path().join("calls-cookie")).unwrap();
        assert!(!err.contains(cookie.trim()));
        assert!(!Path::new(cookie.trim()).exists());
        engine.clear_cookies_txt().await.unwrap();

        assert!(matches!(
            grab("https://youtu.be/wrongOwn001").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            grab("https://youtu.be/mismatch001").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!item.root_path.join(".staging").exists());
        let helper_details = engine.episode_video_details("verified001").await.unwrap();
        assert_eq!(helper_details.2, "20230415");
        assert_eq!(helper_details.3, 123);
        let published = grab(url).await.unwrap();
        assert_eq!(published["node_id"], "episode");
        assert_eq!(published["node_status"], "available");
        let fresh = db.get_catalog_item("show").await.unwrap().unwrap();
        assert_eq!(fresh.metadata_json["is_youtube"], true);
        assert_eq!(fresh.metadata_json["episode_file_count"], 1);
        assert_eq!(fresh.metadata_json["percent_of_episodes"], 100.0);
        let rows = db.list_media_file_details_for_item("show").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].node_ids, ["episode"]);
        assert_eq!(rows[0].media_file_id, published["media_file_id"]);
        assert!(engine.youtube_video_held("verified001").await.unwrap());
        assert!(engine
            .already_owned("different01", Some("episode"))
            .await
            .unwrap());
        assert!(matches!(grab(url).await, Err(MonarrError::Policy(_))));
        assert!(matches!(
            engine.grab_wanted_video("show", None, url).await,
            Err(MonarrError::Policy(_))
        ));
        // A new subscription can enqueue the next upload once, without
        // re-queueing the direct TV import or overwriting its ownership.
        db.upsert_manual_youtube_channel(
            "UCG2CL6EUjG8TVT1Tpl9nJdg",
            "Local Test",
            None,
            "https://www.youtube.com/channel/UCG2CL6EUjG8TVT1Tpl9nJdg",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        for expected in [1, 0] {
            let poll = engine.poll_enabled_channels().await.unwrap();
            assert_eq!(poll["error_count"], 0, "{poll}");
            assert_eq!(poll["videos_queued"], expected, "{poll}");
        }
        assert_eq!(
            db.get_youtube_video("nextVideo01")
                .await
                .unwrap()
                .unwrap()
                .status,
            "queued"
        );
        engine.video_action("nextVideo01", "skip").await.unwrap();
        assert!(matches!(
            engine
                .grab_video_or_url(serde_json::from_value(json!({"url":url})).unwrap())
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.get_youtube_video("verified001").await.unwrap().is_none());
        // Simulate a stale subscription snapshot from before the TV import.
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "verified001".into(),
            extractor: "youtube".into(),
            webpage_url: url.into(),
            title: "duplicate".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(matches!(
            engine.video_action("verified001", "retry").await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(engine.process_queue_batch(1).await.unwrap()["skipped"], 1);
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|line| *line == "caption-throttle")
                .count(),
            1
        );
        assert_eq!(calls.lines().filter(|line| *line == "download").count(), 1);
        assert_eq!(db.list_media_files(Some(item.id)).await.unwrap().len(), 1);
        server.abort();
    }
}
