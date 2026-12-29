use monarr_probe::{
    ffprobe,
    publish::{copy_video, Captions},
    Profile,
};
use serde_json::Value;
use std::path::Path;

// Two seconds of generated gray frames and stereo silence.
#[tokio::test]
async fn packet_copy_embeds_captions_and_preserves_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gray-silence.mp4");
    let mp4 = dir.path().join("subbed.mp4");
    let mkv = dir.path().join("subbed.mkv");
    let sub = Captions {
        language: *b"eng",
        webvtt: "WEBVTT\n\n00:00.150 --> 00:00.500\nFirst\n\n00:00.800 --> 00:01.500\nSecond\n"
            .into(),
    };
    copy_video(&src, &mp4, &[sub], false).unwrap();
    copy_video(&mp4, &mkv, &[], true).unwrap();
    for path in [&src, &mp4, &mkv] {
        let output = ffprobe(Path::new("/missing"), path, Profile::Integrity)
            .await
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        let streams = doc["streams"].as_array().unwrap();
        assert!(
            streams
                .iter()
                .any(|st| st["codec_name"] == "h264" && st["width"] == 128),
            "{doc}"
        );
        assert!(streams.iter().any(|st| st["codec_name"] == "aac"), "{doc}");
        if path != &src {
            let index = streams
                .iter()
                .position(|s| s["codec_type"] == "subtitle")
                .unwrap();
            let text = monarr_probe::decode::subtitle_srt(path, index as u32, 4096).unwrap();
            assert_eq!(text,b"1\n00:00:00,150 --> 00:00:00,500\nFirst\n\n2\n00:00:00,800 --> 00:00:01,500\nSecond\n\n");
            assert!(
                streams
                    .iter()
                    .any(|st| st["codec_type"] == "subtitle" && st["tags"]["language"] == "eng"),
                "{doc}"
            );
        }
    }
    let mut dest = containr::mkv::Demuxer::open_path(&mkv).unwrap();
    assert_eq!(dest.info().timestamp_scale, 1_000);
    let id = dest
        .tracks()
        .iter()
        .find(|t| t.kind == containr::TrackKind::Subtitle)
        .unwrap()
        .id;
    let cues = dest
        .track_packets(id)
        .unwrap()
        .map(|packet| {
            let p = packet.unwrap();
            (p.pts, dest.read_packet(&p).unwrap())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cues,
        vec![(150_000, b"First".to_vec()), (800_000, b"Second".to_vec())]
    );
}
