//! Historical completion evidence only. No paths from the archive are opened,
//! and neither a passkey nor an archived swarm count leaves this parser.
use monarr_metainfo::{
    bencode::{decode_strict, BencodeValue as Value},
    metainfo::{TorrentMetainfo, TorrentVersion, MAX_METADATA_SIZE},
};
use monarr_scoring::parse_episode_title;
use std::collections::HashSet;

pub(super) struct Archive {
    pub(super) meta: TorrentMetainfo,
    pub(super) seed_secs: u64,
    pub(super) uploaded: u64,
    pub(super) downloaded: u64,
    pub(super) category: String,
}

fn dictionary(raw: &[u8]) -> Option<Value> {
    // The strict decoder permits trailing whitespace. The two archived
    // dictionaries must be exact, including the final byte.
    if raw.len() > MAX_METADATA_SIZE || raw.first() != Some(&b'd') || raw.last() != Some(&b'e') {
        return None;
    }
    decode_strict(raw).ok()
}

fn only_keys(value: &Value, names: &[&str]) -> Option<()> {
    value
        .as_dict()?
        .keys()
        .all(|k| std::str::from_utf8(k).is_ok_and(|s| names.contains(&s)))
        .then_some(())
}

fn one_route(tiers: &Value) -> Option<&str> {
    let [tier] = tiers.as_list()? else {
        return None;
    };
    let [entry] = tier.as_list()? else {
        return None;
    };
    entry.as_str()
}

fn check_tracker(root: &Value, resume: &Value) -> Option<()> {
    let route = one_route(resume.dict_get("trackers")?)?;
    // Literal authorities only. No userinfo, escapes, query, fragments,
    // subdomains or alternate ports. Never request this historical URL.
    let (scheme, rest) = route.split_once("://")?;
    let (host, path) = rest.split_once('/')?;
    let key = path.strip_suffix("/announce")?;
    if !matches!(scheme, "http" | "https")
        || !matches!(host, "landof.tv" | "broadcasthe.net")
        || key.len() != 32
        || !key.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    // qBittorrent sometimes stores the sole announce in the resume only.
    if let Some(url) = root.dict_get("announce") {
        if url.as_str()? != route {
            return None;
        }
    }
    if let Some(list) = root.dict_get("announce-list") {
        if one_route(list)? != route {
            return None;
        }
    }
    Some(())
}

fn check_pack(root: &Value, meta: &TorrentMetainfo) -> Option<()> {
    only_keys(
        root,
        &[
            "announce",
            "announce-list",
            "comment",
            "created by",
            "creation date",
            "info",
        ],
    )?;
    let info = root.dict_get("info")?;
    only_keys(
        info,
        &[
            "files",
            "name",
            "piece length",
            "pieces",
            "private",
            "source",
        ],
    )?;
    if info
        .dict_get("source")
        .is_some_and(|s| s.as_str() != Some("BTN"))
        || !meta.is_private
        || meta.protocol_version != TorrentVersion::V1
        || meta.is_single_file
        || !(2..=999).contains(&meta.files.len())
        || !meta.piece_length.is_power_of_two()
        || meta.pieces_v1.is_empty()
        || meta.name.len() > 255
        || meta.name.chars().any(char::is_control)
    {
        return None;
    }
    let pack = parse_episode_title(&meta.name);
    let [season] = pack.season_numbers.as_slice() else {
        return None;
    };
    if !pack.full_season || *season <= 0 || pack.clean_series_title.is_empty() {
        return None;
    }
    let mut numbers = HashSet::new();
    for (entry, file) in info.dict_get("files")?.as_list()?.iter().zip(&meta.files) {
        // Reject alias paths, symlink/padding attributes and implicit files.
        only_keys(entry, &["length", "path"])?;
        let [name] = entry.dict_get("path")?.as_list()? else {
            return None;
        };
        let name = name.as_str()?;
        if file.length == 0
            || name.len() > 255
            || name.starts_with('.')
            || name.chars().any(char::is_control)
            || !matches!(
                file.relative_path
                    .extension()?
                    .to_str()?
                    .to_ascii_lowercase()
                    .as_str(),
                "mkv" | "mp4" | "m4v" | "avi"
            )
        {
            return None;
        }
        let ep = parse_episode_title(name);
        let [number] = ep.episode_numbers.as_slice() else {
            return None;
        };
        if ep.is_split_episode
            || ep.season_numbers != pack.season_numbers
            || ep.clean_series_title != pack.clean_series_title
            || *number <= 0
            || *number as usize > meta.files.len()
            || !numbers.insert(*number)
        {
            return None;
        }
    }
    (numbers.len() == meta.files.len()).then_some(())
}

// A narrow libtorrent v1 resume schema. Unknown keys can carry alternate
// content mappings, tracker overrides, unfinished blocks or priority masks.
fn check_resume(resume: &Value, meta: &TorrentMetainfo) -> Option<String> {
    only_keys(
        resume,
        &[
            "active_time",
            "added_time",
            "allocation",
            "apply_ip_filter",
            "auto_managed",
            "completed_time",
            "disable_dht",
            "disable_lsd",
            "disable_pex",
            "download_rate_limit",
            "file-format",
            "file-version",
            "file_priority",
            "finished_time",
            "httpseeds",
            "i2p",
            "info-hash",
            "info-hash2",
            "last_download",
            "last_seen_complete",
            "last_upload",
            "libtorrent-version",
            "max_connections",
            "max_uploads",
            "name",
            "num_complete",
            "num_downloaded",
            "num_incomplete",
            "paused",
            "pieces",
            "qBt-category",
            "qBt-comment",
            "qBt-contentLayout",
            "qBt-firstLastPiecePriority",
            "qBt-inactiveSeedingTimeLimit",
            "qBt-name",
            "qBt-ratioLimit",
            "qBt-seedStatus",
            "qBt-seedingTimeLimit",
            "qBt-shareLimitAction",
            "qBt-stopCondition",
            "qBt-tags",
            "save_path",
            "seed_mode",
            "seeding_time",
            "sequential_download",
            "share_mode",
            "stop_when_ready",
            "super_seeding",
            "total_downloaded",
            "total_uploaded",
            "trackers",
            "upload_mode",
            "upload_rate_limit",
            "url-list",
        ],
    )?;
    let text = |k| resume.dict_get(k)?.as_str();
    let int = |k| resume.dict_get(k)?.as_int();
    let category = text("qBt-category")?;
    if text("file-format")? != "libtorrent resume file"
        || int("file-version")? != 1
        || resume.dict_get("info-hash")?.as_bytes()? != meta.info_hash_v1
        || resume.dict_get("info-hash2")?.as_bytes()? != [0u8; 32]
        || text("name")? != meta.name
        || !text("qBt-name")?.is_empty()
        || category.is_empty()
        || category.len() > 64
        || !category
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        || text("qBt-contentLayout")? != "Original"
        || text("qBt-stopCondition")? != "None"
        || text("qBt-shareLimitAction")? != "Default"
        || int("qBt-seedStatus")? != 1
        || int("qBt-ratioLimit")? != -2000
        || int("qBt-seedingTimeLimit")? != -2
        || int("qBt-inactiveSeedingTimeLimit")? != -2
    {
        return None;
    }
    for key in ["qBt-tags", "httpseeds", "url-list"] {
        if !resume.dict_get(key)?.as_list()?.is_empty() {
            return None;
        }
    }
    for key in [
        "seed_mode",
        "paused",
        "share_mode",
        "upload_mode",
        "stop_when_ready",
        "super_seeding",
        "i2p",
    ] {
        if int(key)? != 0 {
            return None;
        }
    }
    let priorities = resume.dict_get("file_priority")?.as_list()?;
    let pieces = resume.dict_get("pieces")?.as_bytes()?;
    if priorities.len() != meta.files.len()
        || !priorities.iter().all(|p| matches!(p.as_int(), Some(1..=7)))
        || pieces.len() != meta.pieces_v1.len()
        || !pieces.iter().all(|p| *p == 1)
    {
        return None;
    }
    Some(category.to_owned())
}

pub(super) fn parse(torrent: &[u8], resume: &[u8]) -> Option<Archive> {
    let root = dictionary(torrent)?;
    let resume = dictionary(resume)?;
    check_tracker(&root, &resume)?;
    let mut meta = TorrentMetainfo::from_bytes(torrent).ok()?;
    check_pack(&root, &meta)?;
    let category = check_resume(&resume, &meta)?;
    if root.dict_get("comment") != resume.dict_get("qBt-comment") {
        return None;
    }
    let counter = |key| u64::try_from(resume.dict_get(key)?.as_int()?).ok();
    let added = counter("added_time")?;
    let completed = counter("completed_time")?;
    let now = u64::try_from(chrono::Utc::now().timestamp()).ok()?;
    let active = counter("active_time")?;
    let seed_secs = counter("seeding_time")?;
    let downloaded = counter("total_downloaded")?;
    let uploaded = counter("total_uploaded")?;
    // A completed download can include some duplicate blocks. Reject partial
    // downloads and large differences that could indicate repeated attempts.
    if added == 0
        || completed < added
        || completed > now
        || active > now - added
        || seed_secs == 0
        || seed_secs > active
        || seed_secs > now - completed
        || seed_secs != counter("finished_time")?
        || !(added..=completed).contains(&counter("last_download")?)
        || !(added..=now).contains(&counter("last_upload")?)
        || !(added..=now).contains(&counter("last_seen_complete")?)
        || uploaded == 0
        || downloaded.checked_sub(meta.total_size)? > meta.piece_length
    {
        return None;
    }
    if let Some(created) = root.dict_get("creation date") {
        if !(1..=added).contains(&u64::try_from(created.as_int()?).ok()?) {
            return None;
        }
    }
    meta.announce = None;
    meta.announce_list.clear();
    meta.comment = None;
    meta.created_by = None;
    Some(Archive {
        meta,
        seed_secs,
        uploaded,
        downloaded,
        category,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Value::{Bytes, Int, List};

    fn fields<const N: usize>(values: [(&str, Value); N]) -> Value {
        Value::Dict(
            values
                .into_iter()
                .map(|(k, v)| (k.as_bytes().to_vec(), v))
                .collect(),
        )
    }
    fn set(d: &mut Value, key: &str, value: Value) {
        let Value::Dict(d) = d else { unreachable!() };
        d.insert(key.as_bytes().to_vec(), value);
    }
    fn bytes(s: &str) -> Value {
        Bytes(s.as_bytes().to_vec())
    }
    fn route() -> Value {
        bytes(&format!("http://landof.tv/{}/announce", "Abc9".repeat(8)))
    }
    fn fixture() -> (Value, Value) {
        let name = "Example.S01.1080p.WEB-DL";
        let files = [2, 1]
            .into_iter()
            .map(|n| {
                fields([
                    ("length", Int(16384)),
                    (
                        "path",
                        List(vec![bytes(&format!("Example.S01E0{n}.Story.1080p.mkv"))]),
                    ),
                ])
            })
            .collect();
        let torrent = fields([(
            "info",
            fields([
                ("name", bytes(name)),
                ("files", List(files)),
                ("private", Int(1)),
                ("pieces", Bytes(vec![1; 40])),
                ("piece length", Int(16384)),
            ]),
        )]);
        let meta = TorrentMetainfo::from_bytes(&torrent.encode()).unwrap();
        let resume = fields([
            ("file-format", bytes("libtorrent resume file")),
            ("file-version", Int(1)),
            ("name", bytes(name)),
            ("info-hash", Bytes(meta.info_hash_v1.to_vec())),
            ("info-hash2", Bytes(vec![0; 32])),
            ("trackers", List(vec![List(vec![route()])])),
            ("qBt-category", bytes("tv-sonarr")),
            ("qBt-name", bytes("")),
            ("qBt-contentLayout", bytes("Original")),
            ("qBt-stopCondition", bytes("None")),
            ("qBt-shareLimitAction", bytes("Default")),
            ("qBt-seedStatus", Int(1)),
            ("qBt-ratioLimit", Int(-2000)),
            ("qBt-seedingTimeLimit", Int(-2)),
            ("qBt-inactiveSeedingTimeLimit", Int(-2)),
            ("qBt-tags", List(vec![])),
            ("url-list", List(vec![])),
            ("httpseeds", List(vec![])),
            ("seed_mode", Int(0)),
            ("paused", Int(0)),
            ("share_mode", Int(0)),
            ("upload_mode", Int(0)),
            ("stop_when_ready", Int(0)),
            ("super_seeding", Int(0)),
            ("i2p", Int(0)),
            ("pieces", Bytes(vec![1, 1])),
            ("file_priority", List(vec![Int(1), Int(1)])),
            ("active_time", Int(30000000)),
            ("seeding_time", Int(29999999)),
            ("finished_time", Int(29999999)),
            ("added_time", Int(1600000000)),
            ("completed_time", Int(1600001000)),
            ("last_download", Int(1600001000)),
            ("last_upload", Int(1600002000)),
            ("last_seen_complete", Int(1600002001)),
            ("total_downloaded", Int(33000)),
            ("total_uploaded", Int(100)),
            ("num_complete", Int(0)),
        ]);
        (torrent, resume)
    }
    #[test]
    fn complete_archive_keeps_file_order_and_counters_without_tracker_secrets() {
        let (mut torrent, resume) = fixture();
        let a = parse(&torrent.encode(), &resume.encode()).unwrap();
        assert_eq!(
            a.meta.files[0].relative_path.to_str(),
            Some("Example.S01E02.Story.1080p.mkv")
        );
        assert_eq!(
            (a.seed_secs, a.downloaded, a.uploaded),
            (29999999, 33000, 100)
        );
        assert_eq!(a.category, "tv-sonarr");
        set(&mut torrent, "announce", route());
        let a = parse(&torrent.encode(), &resume.encode()).unwrap();
        assert!(a.meta.announce.is_none() && a.meta.announce_list.is_empty());
    }
    #[test]
    fn partial_conflicting_or_protected_archives_never_supply_evidence() {
        let (torrent, resume) = fixture();
        for (key, value) in [
            ("file_priority", List(vec![Int(1), Int(0)])),
            ("pieces", Bytes(vec![1, 0])),
            ("pieces", Bytes(vec![1])),
            ("info-hash", Bytes(vec![0; 20])),
            ("info-hash2", Bytes(vec![1; 32])),
            ("total_downloaded", Int(30000)),
            ("total_uploaded", Int(-1)),
            ("seeding_time", Int(i64::MAX)),
            ("active_time", Int(1)),
            ("completed_time", Int(1600000001)),
            ("qBt-tags", List(vec![bytes("keep")])),
            ("httpseeds", List(vec![bytes("other")])),
            ("trackers", List(vec![List(vec![route(), route()])])),
            (
                "trackers",
                List(vec![List(vec![bytes(&format!(
                    "http://landof.tv.invalid/{}/announce",
                    "a".repeat(32)
                ))])]),
            ),
            ("mapped_files", List(vec![])),
            ("qBt-tags ", List(vec![])),
        ] {
            let mut broken = resume.clone();
            set(&mut broken, key, value);
            assert!(
                parse(&torrent.encode(), &broken.encode()).is_none(),
                "{key}"
            );
        }
        for (key, value) in [
            ("url-list", List(vec![bytes("other")])),
            ("announce", bytes("http://example.org")),
            ("announce-list", List(vec![List(vec![route(), route()])])),
        ] {
            let mut broken = torrent.clone();
            set(&mut broken, key, value);
            assert!(parse(&broken.encode(), &resume.encode()).is_none(), "{key}");
        }
        // The duplicate field must not be resolved by a last-wins decoder.
        let raw = resume.encode();
        let duplicate = [b"d9:file-name0:9:file-name0:".as_slice(), &raw[1..]].concat();
        assert!(dictionary(&duplicate).is_none());
        assert!(parse(&torrent.encode(), &[raw.as_slice(), b" "].concat()).is_none());
    }
}
