use monarr_probe::decode::*;
use std::path::Path;
fn clip() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/gray-silence.mp4"
    ))
}

#[test]
fn native_aac_seek_and_stream_selection() {
    use monarr_probe::{audio::AudioEncoder, transcode, verify};
    use std::fs::File;

    let mut audio = AudioEncoder::open(File::open(clip()).unwrap(), 0, 0.75).unwrap();
    let mut bytes = Vec::new();
    // At 48 kHz the remaining 1.25 seconds need 58 full blocks and a tail.
    let count = audio.write_adts(&mut bytes).unwrap();
    assert_eq!(count, 59);
    let mut tail = bytes.as_slice();
    for _ in 0..count {
        let (header, _) = oxideav_aac::adts::AdtsHeader::parse(tail).unwrap();
        assert_eq!(header.channel_configuration, 2);
        assert_eq!(header.sampling_frequency_index, 3);
        tail = &tail[usize::from(header.aac_frame_length)..];
    }
    assert!(tail.is_empty());

    let mut target = tempfile::tempfile().unwrap();
    let mut options = transcode::Options::new("copy", "mkv").unwrap();
    options.streams = vec![0];
    let copied =
        transcode::convert(File::open(clip()).unwrap(), &mut target, &options, || false).unwrap();
    assert_eq!(copied, 20);
    let report = verify::verify(target, || false).unwrap();
    assert_eq!(report["video_frames"], 20);
    assert_eq!(report["audio_tracks"], 0);
}
#[test]
fn native_wav_export_and_sync() {
    let mut wav = tempfile::tempfile().unwrap();
    let n = mono_wav(clip(), 0, &mut wav, || false).unwrap();
    assert_eq!(n, 32_000);
    std::io::Seek::rewind(&mut wav).unwrap();
    let reader = hound::WavReader::new(wav).unwrap();
    assert_eq!(reader.spec().sample_rate, 16000);
    assert_eq!(reader.duration() as u64, n);
    let e = energies(clip(), 1, 2, || false).unwrap();
    assert_eq!(e, vec![0; 40]);
    assert!(energies(clip(), 0, 2, || false).is_err());
    assert!(energies(clip(), 1, 2, || true).is_err());
}
#[test]
fn native_video_round_trip() {
    let mut output = tempfile::tempfile().unwrap();
    let n = intra_avc(clip(), &mut output).unwrap();
    assert_eq!(n, 20);
    std::io::Seek::rewind(&mut output).unwrap();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut output, &mut bytes).unwrap();
    let mut d = rust_h264::decoder::OrderedDecoder::new();
    let mut frames = Vec::new();
    for nal in rust_h264::nal::parse_annex_b(&bytes) {
        frames.extend(d.decode_nal(&nal).unwrap())
    }
    frames.extend(d.flush());
    assert_eq!(frames.len() as u64, n);
    assert!(frames.iter().all(|f| (f.width, f.height) == (128, 96)));
}
