# Process media and download supported YouTube releases

[Documentation](README.md) · [Runtime checks](OPERATIONS.md#check-your-dependencies) · [Media benchmark](MEDIA_BENCHMARK.md)

Monarr can copy tracks, convert sound and picture, search for damage and serve compatible recordings entirely in Rust. It also reads media metadata, downloads supported YouTube streams and saves captions without running FFprobe, yt-dlp or Deno. **FFmpeg feature parity is incomplete.** Keep the optional FFmpeg package for accelerated video encoding, unsupported HDR formats, other codecs, unusual edits and incompatible live sources.

| I want to… | Start with | Check the result |
| --- | --- | --- |
| Inspect a file for damage | [`media-verify`](#local-media-and-book-commands) | Compare decoded tracks and duration with the source. An unsupported codec leaves the result inconclusive. |
| Change a container without re-encoding | [`remux`](#local-media-and-book-commands) | Verify the new file and confirm the player supports the original codecs. |
| Make a compatibility copy | [`media-transcode`](#local-media-and-book-commands) | Check quality, audio and subtitles. Preserve the original, especially for [HDR material](#hdr-to-sdr). |
| Serve a browser or record a channel | [Playback](NATIVE_PLAYBACK.md) or [Live TV and DVR](NATIVE_DVR.md) | Try a seek and test every required audio track on the intended device. |
| Download video and captions | [Feed configuration](#upgrading) | Choose embedded captions or separate WebVTT files. Check language and timing. |
| Create or align subtitles | [Speech recognition](NATIVE_SPEECH.md) or [subtitle timing](NATIVE_SUBTITLE_SYNC.md) | Review the new or adjusted cues against the soundtrack. |
| Look up a book | [Calibre inspection](NATIVE_CALIBRE.md) | Compare identifiers and formats before authorizing delivery. |

## Before removing FFmpeg

Two checks now run entirely in Rust. [Audiobook imports](../crates/monarr-probe/src/audio_part.rs) read tags and decode each MP3 or supported AAC-LC M4B on the same file descriptor. Monarr counts samples, allows for encoder delay and padding, then checks the result against the declared duration and chapter boundaries. Unsupported edit lists, mismatched containers, damaged packets or a changed source block approval.

[Guardian’s episode order check](../crates/monarr-guardian/src/withdrawal/archive/order.rs) hashes compressed audio packets in order using [a native worker](../crates/monarr-probe/src/evidence.rs). Both Matroska files must have a single unambiguous audio stream. Re-encoding the audio, truncating a file or adding a second audio track cannot prove an identical replacement. Ordinary Mycelium transfers and qBittorrent seeding do not run either check.

The [image build option](OPERATIONS.md#media-tools) controls whether the executable is installed. It does not change codec coverage. Keep the default image if you depend on hardware encoding, complex HDR processing or media that needs a compatibility decoder. The two checks above never fall back to FFmpeg. For a minimal installation see [the single-executable image](OPERATIONS.md#single-executable-image).

## Local media and book commands

Choose one example and substitute your own local paths. Each row is independent. Exports stage beside the destination and refuse to overwrite an existing file. Keep enough room for the output and start with a short clip. Audio track numbers begin at **1** for `media-export`. Container stream indices begin at **0** for `media-transcode --streams`.

```sh
monarr media-verify episode.mp4
monarr media-export episode.mp4 speech.wav --audio-track 1
monarr media-export episode.mkv stereo.aac --audio-track 1
monarr media-transcode episode.mkv converted.mp4 --codec h264 --quality 23 --preset veryfast
monarr media-transcode hdr.mkv standard.mp4 --codec h264 --tone-map
monarr media-transcode episode.mp4 selected.mkv --codec copy --streams 0,1
monarr media-export clip.mp4 analysis.h264
monarr remux episode.mp4 episode.mkv
monarr calibre-inspect /absolute/path/to/calibre-library 42
```

* `media-verify` decodes every supported audio and video track and prints a JSON report. It checks packet and picture counts, decoded audio duration and the overall timeline. `audio_samples` counts decoded samples including priming. `duration_us` reports presentation length in microseconds after supported timeline edits. A header by itself cannot pass. Decoding can expose corruption but does not prove that a file matches a specific original.
* `remux` copies compressed tracks without decoding. `media-transcode` verifies the staged output by decoding it before publication, including when `--codec copy` is used. It copies selected audio and subtitles and re-encodes the first selected video unless copying. Without `--streams` it keeps all tracks. Explicit indices start at zero and must be in increasing source order.
* The AAC export writes stereo AAC-LC with ADTS headers. Sound conversion supports common AAC-LC, AC-3, E-AC-3, DTS core and mono or stereo Opus tracks. For Matroska it also handles FLAC at 16 or 24 bits, conventional Layer III frames and mono or stereo little-endian integer PCM at 16, 24 or 32 bits. It preserves the centre channel when mixing surround dialogue. ADTS does not store gapless trim instructions. The last audio frame can contain padding.
* The WAV export mixes the selected track down to mono 16 kHz, 16-bit PCM. Track numbering begins at one. The speech worker uses the same extraction code. A simple MP4 edit list trims encoder padding before sampling. The output is limited to just under 511 MiB. Unsupported tracks, codec changes and discontinuous timestamps can prevent extraction.
* The AVC export decodes a single progressive 8-bit 4:2:0 H.264 track in MP4. It writes an Annex B elementary stream with every frame independently encoded. This preserves decoded image samples but can produce very large files. There is no audio, container playback clock, subtitle track or hardware acceleration. Use remux for compatible packet copying with audio and timestamps.
* The book command requires `media-books` and an absolute canonical library directory. It opens `metadata.db` read-only and reports the book ID, identifiers and recorded formats. An absent ID returns an empty array. A recorded format does not prove its file is on disk. Use [Calibre Content Server delivery](NATIVE_CALIBRE.md) for a missing EPUB. It needs explicit approval and an existing book. Remove local `calibredb` command settings before enabling a delivery.

### HDR to SDR

A screen that expects ordinary SDR can show a flat or washed-out image if it receives HDR values without conversion. For a separate copy, run `monarr media-transcode hdr.mkv standard.mp4 --codec h264 --tone-map`. Both MP4 and Matroska outputs are supported. The command keeps the source, copies the remaining selected tracks and verifies the new file before publishing it. The option rejects SDR, unknown colour tags and packet copy. Existing file recipes never opt in automatically.

The [Rust converter](../crates/monarr-probe/src/transcode/tone.rs) accepts supported 10- or 12-bit 4:2:0 video tagged as limited-range BT.2020 with a non-constant luminance matrix and PQ or HLG transfer. The browser's software H.264 encoder uses this conversion for qualifying HDR input. Direct playback and packet copy keep the original signal. A screen's HDR capabilities alone do not trigger a new encode.

The transform assumes a 1,000 nit HDR display and a 100 nit SDR display. It uses [BT.2100](https://www.itu.int/rec/R-REC-BT.2100-3-202502-I/en) for the transfer functions, [BT.2446-1 Method A](https://www.itu.int/dms_pub/itu-r/opb/rep/R-REP-BT.2446-1-2021-PDF-E.pdf#page=10) for luminance and colour correction, then a [linear-light gamut conversion](https://www.itu.int/dms_pub/itu-r/opb/rep/R-REP-BT.2407-2017-PDF-E.pdf#page=4) to BT.709. The result is 8-bit limited-range SDR. Highlights above the assumed peak and colours outside the display gamut can clip. The converter does not apply dynamic metadata or support Dolby Vision grading. Keep the original HDR master.

For a short offline check, run `cargo test --locked -p monarr-probe --lib native_hdr`. The fixtures are three frames of synthetic grey steps and colour swatches in 10-bit HEVC with silent AAC. The tests cover PQ and HLG, both container directions, playback timestamps, colour tags, reference levels and refusal of ambiguous requests.

### Queued conversion

CPU recipes try the native worker for supported MP4 and Matroska outputs. The worker can select tracks, copy packets or encode H.264, HEVC, AV1 and VP9. These are software encoders. Quality values and preset names are approximate across different encoders. HEVC uses a quantizer setting. For video conversion the native output is 8-bit 4:2:0 SDR. Decoder support includes progressive AVC, HEVC, AV1 and VP9 with supported sample descriptions. A high bit depth SDR input can lose precision when converted. Preserve the compressed tracks when that matters.

The worker uses a private output file. Monarr separately inspects the full stream inventory and decodes the staged result before publication. A completed recipe reports `conversion_engine` as `rust_packet_copy`, `rust_video` or `ffmpeg`. Dry runs report native eligibility and show the compatibility command for review. Explicit hardware requests keep their selected encoder. An unsupported input can fall back to FFmpeg when installed. Failed validation, cancellation or loss of the job lease prevents installation. Hardlinked or protected sources keep the existing copy-on-write rules and publication receipts.

The integrity scanner tries the Rust decoder first. A clear header mismatch or corroborated structural truncation in supported Matroska, MP4/MOV and basic WAVE files can establish damage. An unsupported codec, incomplete inventory, missing tool or inconclusive decode alone cannot trigger a replacement search.

### Timing over long recordings

Monarr rounds each absolute timestamp to the nearest microsecond where a new clock is needed. It subtracts neighbouring boundaries to obtain durations. At 24 fps the first three boundaries after zero are 41,667, 83,333 and 125,000 microseconds. The intervals alternate between 41,667 and 41,666 as needed. Rounding every interval up would add 57.6 milliseconds to two hours. Existing audio sample clocks, exact track timing and the 90 kHz MPEG clock stay in their own units. Subtitles use each format’s native precision. [Two-hour playback measurements](NATIVE_PLAYBACK.md#timing-over-a-full-movie) include the existing difference between audio and video end times.

MP4 can shorten the last AAC packet to match the recording. When copying supported AAC-LC into Matroska, Monarr retains the compressed audio and records the unused samples as `DiscardPadding`. In the 750 ms test clip the whole packets occupy 768 ms. The player can discard the final 18 ms without re-encoding the sound.

### Subtitles and speech

The `full` and `nas-mediacenter` profiles include `native-speech`. For other builds, add that feature. Enable `media_subtitles` and set `MONARR_WHISPER_MODELS` to an absolute, read-only directory. The [local speech worker](NATIVE_SPEECH.md) accepts Base or Small APR weights and supported multilingual Tiny through Large v3 Turbo GGML weights, including selected quantized variants. A matching APR model takes precedence. Monarr never downloads a model. Pinned Russian YouTube episodes can use the native worker for both initial detection and independent review. Unsupported source audio, original-channel decoding or language tag edits can still require FFmpeg.

A speech job loads weights once and reuses them across 30-second windows. [Processor selection](NATIVE_SPEECH.md#choose-the-processor) defaults to CPU on Linux and automatic Metal acceleration on Apple Silicon. See the [release benchmark](SPEECH_BENCHMARK.md) for CPU time, elapsed time, memory and transcript quality, and the [caption workflow check](SPEECH_BENCHMARK.md#check-the-caption-workflow) for audio extraction and publication.

[Subtitle timing](NATIVE_SUBTITLE_SYNC.md) runs in Rust. Automatic sync checks a text reference first. Set `allow_audio_sync = true` in `[arr.subtitles]` to allow soundtrack matching when no usable reference is available and the memory budget permits. Choose `sync_mode = "rust_audio"` to request it directly. Native text extraction covers compatible MP4 timed text and Matroska UTF-8, WebVTT, ASS and SSA. The SRT converter removes ASS and SSA styling. Silence, ambiguous timing and unsupported sources leave the sidecar untouched.

## Upgrading

Review [the runtime migration steps](OPERATIONS.md#upgrading-the-runtime) for the retired speech, subtitle and Calibre commands. In particular, remove `MONARR_WHISPER_CLI` before attempting transcription.

1. Rebuild the runtime image. Remove the old `MONARR_MEDIA_TOOLS` build argument and the yt-dlp and Deno version and checksum options from release commands. For the optional media-center image, supply an empty runtime bundle or model files alone with a matching `SHA256SUMS`.
2. Remove `media.ffprobe_bin`, `arr.feeds.yt_dlp_bin` and `MONARR_CAPTION_YTDLP` overrides. Legacy binary keys still parse. They cannot enable an external extractor. Existing API fields such as `yt_dlp` and `use_ffprobe` retain their names for clients.
3. Review feed presets. Choose MP4 (default) or MKV for compatible video and M4A for audio. Monarr copies compressed packets without re-encoding. Allow staging space for both the original and the new file.
4. Choose one caption mode per video preset. Set `embed_subtitles = true` to include text in the file, or disable embedding and set `write_sidecar_subtitles = true` for separate WebVTT files. Choose 1–16 entries in `subtitle_languages`, for example `["en"]`. Explicit requests can stop publication when a track is missing. Global embedding is best effort if the caption service is unavailable.
5. For an authorized watch session, use the existing YouTube cookie vault or configure `arr.feeds.cookies_file` with a private Netscape cookie file. The downloader filters cookies by domain, path and expiry. It sends session cookies only to the fixed HTTPS watch page with redirects disabled. Media, manifest and caption requests receive no session header. A login alone does not guarantee downloadable streams.

## What the Rust code covers

| Area | Behavior | Limits |
| --- | --- | --- |
| P0 · Media inspection | WAVE/RF64, PCM AIFF, FLAC, MP3, Opus, Vorbis, AAC-LC (including ADTS), MP4, Matroska and WebM. Includes supported MP3 cover art and chapters, M4B chapters, MP4 timing and rate fields, video color and HDR metadata, and Matroska attachment names, types and sizes. | Inspection reads structure and metadata. It cannot certify decoded frames. Unsupported tags, codecs, unknown segment sizes and large tables can prevent complete reports. Summary views can show partial headers. Detailed checks treat missing evidence as inconclusive. |
| P1 · YouTube | Discovery, playlists, uploader checks, direct streams, language selection, supported format expressions, MP4/M4A muxing and MKV output from compatible MP4. When direct URLs are missing, a static single-period DASH manifest can provide whole-file URLs on approved media hosts. | No general multi-site extractor, live manifest capture, segmented DASH templates or lists, protected streams, sponsor removal or arbitrary helper arguments. |
| P2 · Player data and captions | Reads player JSON in watch-page assignments and literal JSON.parse calls. Validates identity and availability. Creator captions can be sidecars or embedded plain text. Standalone public subtitle jobs can also request automatic captions. | Rust reads data without executing scripts. Players requiring JavaScript challenges or signature transformations can fail. Embedded cues must be ordered and nonoverlapping. Styling and layout are discarded. Use sidecars to retain WebVTT formatting. |
| P3 · Distribution | Monarr no longer launches FFprobe, yt-dlp or Deno for these workflows. Release staging checks the selected FFmpeg package policy and optional Whisper assets. | Older images may still contain the programs. Developer comparisons may still use independent reference tools. |

## Focused offline verification

Run from the repository root with the locked dependencies available.

```sh
cargo test --locked -p monarr-probe --test packet_copy --test native_export
cargo test --locked -p monarr-probe --lib -- audio_part:: single_audio_hash_requires native_matroska_audio_blocks native_hdr_
cargo test --locked -p monarr-postprocess --lib -- native_audio_sync_aligns_bursts
cargo test --locked -p monarr-arr --lib -- native_calibre_ native_conversion_
cargo test --locked -p monarr-mediaserver -p monarr-livetv -p monarr-probe --lib -- native_packet_copy_router native_transport two_hour_clocks_keep_their_phase native_inventory_many_microsecond_clusters
cargo test --locked -p monarr-probe --lib -- speech_retag_
cargo test --locked -p monarr-probe --example speech_benchmark --features reference-tools
cargo test --locked -p monarr-postprocess --lib --features 'native-speech,whisper-apr/simd,whisper-apr/parallel' -- transcription_defaults_apply_only_to_omitted_options queued_caption_aliases_share_one_sidecar transcription_languages_match_worker_tokens_only_for_local_speech
cargo test --locked -p monarr --bin monarr -- ggml_ speech_cue_boundaries speech_votes native_calibre_delivery
cargo test --locked -p monarr-probe --lib -- standalone_audio_boundaries mp3_refuses_discontinuities
cargo test --locked -p monarr-arr -p monarr-kernel --lib -- native_feed_to_library_packet_copy native_watch_cookie_scope should_prefer_native_youtube_download_prioritizes_builtin_engine static_dash_files_obey_cdn_and_protection_policy watch_data_literals_without_javascript native_watch_page_checks
```

To check a packaged executable, set `MONARR` to its absolute path. These commands use the synthetic clip in this repository and a new output directory.

```sh
out="$(mktemp -d)"
"$MONARR" media-transcode crates/monarr-probe/tests/fixtures/hdr-pq.mp4 "$out/standard.mkv" --codec h264 --tone-map
"$MONARR" media-verify "$out/standard.mkv"
```

Expect three video frames, one audio track and `duration_us` of 750000. For a full import and recovery check, run `python3 scripts/verify_audiobook_import.py --binary "$MONARR"` or `python3 scripts/verify_audiobook_pack.py --binary "$MONARR"`. These test drivers use FFmpeg to create temporary audio samples. They start Monarr with an empty helper search path.

The local conversion check takes a verified [two-second clip](../crates/monarr-probe/tests/fixtures/gray-silence.mp4) through the job queue with unavailable FFmpeg and FFprobe paths. It checks the published file and reverses the operation, comparing the original bytes. The separate integrity check exercises cancellation and a complete decode.

On 28 December 2026 the full macOS build also passed an end-to-end check with `PATH` pointing to an empty location. The CLI and the worker processes read the same clip and wrote H.264 MP4 and packet-copy MKV files. All 20 pictures, the audio stream hash and the 2,000,000-microsecond presentation length survived. The WAV export contained 32,000 mono samples at 16 kHz. A separate FFmpeg process decoded the results, including the raw AAC and AVC exports. Truncated input produced no published output and a second conversion to an existing path left its contents unchanged. This check covers the local software path. See the [release benchmark](MEDIA_BENCHMARK.md) for speed and quality.

The queue check polls a local Atom channel twice. Only the first poll queues a download. A loopback player and media server supply a synthetic two-second clip. The check inspects the published MKV, database entry, events and a second queue pass. The packet-copy check covers caption timing separately. These checks do not exercise a live account or prove compatibility with future player changes. See the [consolidation record](RUST_CONSOLIDATION.md) for historical comparisons.
