# Rust media engine roadmap

[Documentation](README.md) · [Format support](NATIVE_MEDIA.md) · [Benchmarks](MEDIA_BENCHMARK.md) · [Stage status](#progress)

**29 December 2026.** The default image retains FFmpeg for hardware encoding and incompatible inputs. Before omitting it, test the actual files, player and recording sources you plan to use. Follow the [migration checklist](NATIVE_MEDIA.md#before-removing-ffmpeg) and check the [optional image configuration](OPERATIONS.md#single-executable-image).

| Workflow | Current scope |
| --- | --- |
| [Video and audio](NATIVE_MEDIA.md) | Software conversion, stream selection and full-file verification for supported formats. [PQ and HLG tone mapping](NATIVE_MEDIA.md#hdr-to-sdr) covers tagged, limited-range inputs. |
| [Playback](NATIVE_PLAYBACK.md) and [DVR](NATIVE_DVR.md) | Test the client, container and stream combination. A successful export alone cannot establish live playback support. |
| [Subtitle alignment](NATIVE_SUBTITLE_SYNC.md) and [speech](NATIVE_SPEECH.md) | Rust handles timing and local transcription. Speech requires matching weights. Review the [separate speech measurements](SPEECH_BENCHMARK.md). |
| [File identity](NATIVE_MEDIA.md#before-removing-ffmpeg) | Audiobook validation and Guardian’s audio hash run without external helpers. |

The design, inventory and deployment evidence below describe the 24 December baseline on `main` at `cde47599`. The [progress table](#progress) records later work. Full FFmpeg coverage remains open.

[Start here](#start-here) · [What parity means](#what-parity-means) · [Evidence](#evidence) · [Current FFmpeg jobs](#current-ffmpeg-jobs) · [Design](#design) · [Rules that never bend](#rules-that-never-bend) · [How results are compared](#how-results-are-compared) · [Stages](#stages) · [Known traps](#known-traps) · [Risks](#risks-and-stop-rules) · [Owner decisions](#owner-decisions) · [Progress](#progress)

## Start here

Use this sequence when continuing a stage.

1. Read this whole file, then [CONTRIBUTING.md](../CONTRIBUTING.md) and [the Rust consolidation plan](RUST_CONSOLIDATION.md).
2. Run `git fetch` and work in your own worktree, cut from the latest `origin/main`. Other agents may be using the main checkout.
3. Select one open exit check from the [progress table](#progress). Identify its device, input, expected output and failure case.
4. Re-check any fact here that you rely on. The baseline uses function names from `cde47599`.
5. Before calling a stage done, run every exit check and record the commands and results in the progress table. Report a failed check as failed. Never loosen a check to pass it.

**This file does not grant permission.** Ask the owner in your own session before you:

- download or add packages (list the names, versions and sizes)
- run anything on the live server, even read-only tests
- push, merge, release or deploy
- create a repository, or delete anything you did not create
- change a job's default from `ffmpeg`, or remove FFmpeg from the image

## What parity means

Compare the same input and request on both engines. Judge the output, timing, resource use and recovery. The compatibility decision concerns the media a user receives.

| Ring | Covers | Commitment |
|---|---|---|
| **1. Monarr's jobs** | Every row in [Current FFmpeg jobs](#current-ffmpeg-jobs) | Required before FFmpeg is removed |
| **2. Likely media** | Formats a home library, tuner or YouTube download can plausibly contain | Required before FFmpeg is removed |
| **3. Everything else** | The remaining formats, filters and protocols in the reference FFmpeg build | Ongoing, tracked on a public scoreboard |

Ring 3 may never be complete. FFmpeg keeps growing, and some formats have no public specification. The scoreboard must always show what is missing. Never describe the engine as having full parity while it lists gaps.

## Evidence

Collected on 24 December 2026.

### What a library needs

320 files were picked at random from one real library and inspected with FFprobe 6.1.2. 317 were readable.

| Property | Result |
|---|---|
| Video | H.264 314 · AV1 3 |
| Pixels | 8-bit 4:2:0 in 316 · 10-bit in 1 |
| Height | 720 243 · 1080 44 · smaller 30 |
| Container | Matroska 255 · MP4/MOV 62 |
| First sound track | E-AC-3 137 · AAC 100 · AC-3 64 · DTS 13 · Opus 1 · none 2 |
| Subtitle tracks | SubRip 1,940 · PGS 20 · ASS 2 · VobSub 2 |

What browser playback needs, counting only 8-bit H.264 with AAC as playable unchanged:

| Work needed | Files | Share |
|---|---|---|
| Repackage at most | 100 | 32% |
| Convert the sound, copy the picture | 213 | 67% |
| Convert the picture | 4 | 1% |

This is one library, so ring 2 must not be narrowed to match it. It does set the order: repackaging and sound come before video encoding.

### What Monarr does today

- **Seeking re-encodes the picture.** In [`build_hls_delivery_args_with_codec`](../crates/monarr-mediaserver/src/lib.rs), any start position above zero takes the video-transcode path, even when the picture could be copied.
- **Starting is slow.** Recorded runs in [RUST_CONSOLIDATION.md](RUST_CONSOLIDATION.md) show the first segment after about 4.2 seconds.
- **The release build is a static musl binary.** It cannot load graphics drivers at run time.
- **The measured server has a 16-thread Intel processor with integrated graphics.** The Monarr container there has no access to the graphics device, so conversion uses the processor today.

### What OxideAV offers

These are its own published claims unless marked *measured*. **Nothing has been run yet.** Stage 0 tests them.

- *Measured:* 152 repositories and about 250 MB of Rust, roughly 6.6 million lines. Monarr has roughly 1.3 million. The project is eight months old. In the two repositories checked, one maintainer made nearly all the commits.
- *Measured:* the 26 packages checked are MIT-licensed, published on crates.io and declare Rust 1.95 or later.
- Reads H.264, H.265, AV1, VP9, MPEG-2, AAC, AC-3, E-AC-3, DTS core, Opus, MP3, FLAC and Vorbis. Reads and writes MP4, Matroska and MPEG-TS.
- Creates H.264 at 43 frames per second for a 1080p test clip on four threads of its author's machine.

**Gaps found in its documentation:** no HLS playlist writer, no video deinterlacer, no HDR tone mapping, no Dolby Vision, no TrueHD and no VC-1. VA-API support is partial for reading and absent for writing.

**Gap to the reference FFmpeg 6.1.2 build (*measured*):** FFmpeg reads 485 codecs. 93 match an OxideAV identifier by exact name. That is a lower bound because names differ. FFmpeg also has 361 demuxers, 182 muxers and 505 filters.

## Current FFmpeg jobs

Every place non-test code starts FFmpeg or FFprobe at `cde47599`. Rebuild this list at the start of each stage with:

```bash
git grep -nE 'ffmpeg|ffprobe' -- 'crates/**/*.rs' 'bin/**/*.rs'
```

| Job | Code | What it asks for | Stage |
|---|---|---|---|
| Inspect a file | [`monarr-probe`](../crates/monarr-probe/src/lib.rs) `ffprobe`, `sanitized_command` | Streams, format, chapters, packets. Rust already handles some files and defers the rest | 2 |
| Fingerprint one sound track | [`monarr-probe`](../crates/monarr-probe/src/lib.rs) `single_audio_sha256` | A hash of a single sound track | 3 |
| Browser playback (HLS) | [`monarr-mediaserver` `hls.rs`](../crates/monarr-mediaserver/src/hls.rs) `spawn_session_dir_and_child`; arguments in [`lib.rs`](../crates/monarr-mediaserver/src/lib.rs) `build_hls_delivery_args_with_codec`, `push_hls_mux_args_ext` | Copy or H.264, AAC stereo 128 kbit/s, 2-second TS or fMP4 segments, 30-segment window | 2, 4 |
| Progressive MP4 playback | [`monarr-mediaserver`](../crates/monarr-mediaserver/src/lib.rs) `serve_progressive_transcode`, `build_progressive_mp4_args_at` | Fragmented MP4 to a pipe | 2, 4 |
| Subtitle timing | [`audio_sync.rs`](../crates/monarr-postprocess/src/audio_sync.rs) `decode` | One track as 8 kHz mono 16-bit PCM, 100–3400 Hz band, gaps filled | 3 |
| Speech for captions | [`captions.rs`](../crates/monarr-postprocess/src/postprocess/captions.rs) `generate` | One track as 16 kHz mono WAV, at most 512 MiB | 3 |
| Spoken-language check | [`spoken.rs`](../crates/monarr-arr/src/domains/youtube/spoken.rs) `decoder`, `sample` | Short 16 kHz mono samples from an offset | 3 |
| Embedded subtitles | [`providers.rs`](../crates/monarr-postprocess/src/providers.rs) `extract_admitted` | One text track as SRT | 3 |
| Damage check | [`checkrr.rs`](../crates/monarr-arr/src/postops/checkrr.rs) `verify_ffmpeg_decode_with_timeout` | Decode the first video and sound track, stop at the first error, report how far it got | 3 |
| Check after re-encoding | [`tdarr.rs`](../crates/monarr-arr/src/postops/tdarr.rs) `validate_decoded_media_cancellable` | Decode every video and sound track | 3 |
| Library re-encoding | [`tdarr.rs`](../crates/monarr-arr/src/postops/tdarr.rs) `run_ffmpeg_cancellable`, `build_recipe_ffmpeg_plan`, `resolve_encoder_and_hw_args` | H.264, H.265, AV1 or VP9 in software, or VA-API, QSV, NVENC and VideoToolbox. Keeps other tracks | 6 |
| Live TV to TS or HLS | [`ingest_pipe.rs`](../crates/monarr-livetv/src/proxy/ingest_pipe.rs) `pump_ffmpeg_stdout_with_pipe`, `pump_ffmpeg_transcode_hls`; arguments in [`monarr-kernel` `ffmpeg.rs`](../crates/monarr-kernel/src/ffmpeg.rs) | Copy or H.264, 4-second segments, 6-segment window, reconnects | 5 |
| Live TV in the browser | [`web_player.rs`](../crates/monarr-livetv/src/proxy/web_player.rs) `spawn_ffmpeg_fmp4_response`; arguments in [`monarr-kernel` `ffmpeg.rs`](../crates/monarr-kernel/src/ffmpeg.rs) `build_live_fmp4_args` | Low-latency fragmented MP4 | 5 |
| Finish a recording | [`dvr.rs`](../crates/monarr-livetv/src/dvr.rs) `remux_and_publish_dvr`; arguments in [`monarr-kernel` `ffmpeg.rs`](../crates/monarr-kernel/src/ffmpeg.rs) `build_dvr_remux_args` | Copy TS into MKV or MP4 and rebuild timestamps | 5 |
| Scheduled channels | [`playout.rs`](../crates/monarr-livetv/src/playout.rs) `try_open_playout_stream_response`, `build_playout_ffmpeg_args` | Join mid-programme at an exact offset, output TS at playback speed | 5 |
| Custom live options | [`monarr-kernel` `ffmpeg.rs`](../crates/monarr-kernel/src/ffmpeg.rs) `validate_ffmpeg_extra_args` | Allowlisted options, including `yadif`, `bwdif` and `loudnorm` | 5 |
| YouTube merging | [`youtube.rs`](../crates/monarr-arr/src/domains/youtube.rs) passes `--ffmpeg-location` to `yt-dlp` | `yt-dlp` merges and fixes files itself | 7 |
| Startup check | [`helper_check.rs`](../bin/monarr/src/helper_check.rs) `run_version_probe` | Tool version and capabilities | 7 |

Related Rust code to reuse:

- [`youtube_native_muxer.rs`](../crates/monarr-arr/src/domains/youtube_native_muxer.rs) joins MP4 video and sound.
- [`hls_follower.rs`](../crates/monarr-livetv/src/proxy/hls_follower.rs) reads live HLS playlists.
- [`playback_plan.rs`](../crates/monarr-mediaserver/src/playback_plan.rs) decides what each client can play.
- [`admission.rs`](../crates/monarr-kernel/src/admission.rs) limits memory, scratch space and child processes.

## Design

### Why not fork all of OxideAV

| Option | Verdict |
|---|---|
| Rewrite all 152 repositories | Rejected. Monarr would own five times its current code, mostly for formats it does not use |
| Call OxideAV directly from each feature | Rejected. Its versions are mostly `0.0.x`, so every breaking change would reach every feature |
| **Own the engine, use OxideAV for format parts** | **Chosen.** Monarr owns timing, jobs, streaming, live TV and error handling. Format parts sit behind one interface and can be replaced one at a time |

### Crates and process

- Add `crates/monarr-engine`. It holds the job types, the timeline, packaging, comparison and all OxideAV use. No other Monarr crate may depend on `oxideav-*`.
- Add a hidden `monarr media-worker` command to the existing binary. Each job runs in its own worker process, as FFmpeg does today. A crash, hang or memory spike ends the worker, not Monarr.
- Put the engine behind a Cargo feature, `native-media`, that is off by default until stage 2 passes. The lean builds in [CONTRIBUTING.md](../CONTRIBUTING.md#verification-gates) must still compile without it.

**Worker contract**

| Channel | Use |
|---|---|
| stdin | The already-verified media file, opened read-only by Monarr. This matches the existing `/dev/fd/0` input |
| Job file | A JSON job in a private scratch folder (folder mode 0700, file mode 0600). No paths from the library and no secrets |
| stdout | The media stream, for jobs that stream. Otherwise JSON events: progress, warning, result, failure |
| stderr | A size-limited log |
| Scratch folder | The only place the worker may write |

Live jobs need network input. Keep fetching in Monarr, which already applies network policy, and pipe the bytes to the worker. The worker itself gets no network access.

The worker limits its own memory, processor time, open files and output size before reading any input. Where the system supports it, it also restricts its own file access. Check for that support when the worker starts and report what is active. Use safe Rust interfaces only.

**Job types:** `Inspect`, `Fingerprint`, `Verify`, `ExtractPcm`, `ExtractSubtitle`, `Package`, `Encode`, `Live`, `Playout`. Version the job format from the first commit and refuse unknown versions.

### Switching engines

Add one setting per job type, with three values:

| Value | Behaviour |
|---|---|
| `ffmpeg` | Today's behaviour. The default |
| `compare` | FFmpeg's result is used. The engine runs afterwards at low priority and any difference is recorded |
| `native` | The engine's result is used. If it fails before any output reaches the user, FFmpeg runs instead and the fallback is counted |

New settings and API fields must be additive. An old configuration file must behave exactly as before.

### Packages

[deny.toml](../deny.toml) refuses Git sources, so use exact crates.io versions (`=x.y.z`). Turn off default features and enable only what a stage needs. All of these were published and not withdrawn on 24 December 2026:

| First needed | Packages |
|---|---|
| Stage 0 | `oxideav-core` 0.1.44 · `oxideav-source` 0.2.0 · `oxideav-mkv` 0.0.13 · `oxideav-mp4` 0.0.12 · `oxideav-mpegts` 0.0.5 · `oxideav-h264` 0.2.1 · `oxideav-aac` 0.2.0 · `oxideav-ac3` 0.0.13 · `oxideav-dts` 0.0.4 · `oxideav-opus` 0.1.2 · `oxideav-audio-filter` 0.2.0 · `oxideav-subtitle` 0.2.0 |
| Stage 3 | `oxideav-h265` 0.0.20 · `oxideav-av1` 0.1.25 · `oxideav-vp9` 0.0.16 · `oxideav-mpeg12video` 0.0.15 · `oxideav-mp3` 0.1.5 · `oxideav-flac` 0.0.14 · `oxideav-vorbis` 0.0.14 · `oxideav-ass` 0.0.12 · `oxideav-sub-image` 0.0.10 |
| Stage 4 | `oxideav-pixfmt` 0.1.14 · `oxideav-image-filter` 0.1.6 |
| Optional | `oxideav-bitstream` 0.0.5 · `oxideav-generator` 0.1.7 · `oxideav-vaapi` 0.0.6 |

- Several packages have many withdrawn versions, so an exact version matters. Upgrade one package at a time and rerun the full comparison each time.
- When a part fails and upstream has no fix, copy that one package to `third_party/<name>`, keep its licence, record the version it came from and use `[patch.crates-io]`. Offer the fix upstream if the owner agrees.
- Do not use [wedeo](https://github.com/sharifhsn/wedeo). It is LGPL, which Monarr's licence rules do not allow.

## Rules that never bend

1. **Original files are never changed.** The worker only gets a read-only file. New files are written to scratch, checked, then moved into place by Monarr's existing publishing code.
2. **One bad file cannot hurt Monarr.** Every job has limits on time, memory, output size and scratch space. Hitting one gives a clear failure.
3. **No silent damage.** If the engine is unsure about a file, it says so and hands over to FFmpeg. After FFmpeg is removed, it fails clearly.
4. **A stopped job leaves nothing behind.** Cancelling, losing access or restarting stops the worker and clears its scratch folder.
5. **Existing safeguards stay.** Session ownership, access removal, file replacement checks, network rules and admission limits apply equally to both engines.
6. **Never read FFmpeg's source code**, or code derived from it, while building this. Its licence could then apply to Monarr. Use public specifications, and compare against FFmpeg's *output*.
7. **`unsafe` stays forbidden in Monarr's crates.** Any exception for the graphics helper in stage 6 needs the owner's decision.
8. **No private media in the repository.** Commit only generated clips. Library tests record counts, formats and hashes, never titles or paths.

## How results are compared

Build one tool, `monarr-engine`'s `compare` module, and use it in every stage. The reference is FFmpeg 6.1.2. Record its exact version and build options with each result.

| Output | Equal means |
|---|---|
| Copied video or sound | Every packet's contents are identical after normalising packaging. Timestamps are within one tick of the output clock |
| Decoded H.264, H.265, AV1, VP9 | Every frame is identical, compared by hash |
| Decoded MPEG-2, MPEG-4 Part 2 | At least 45 dB PSNR on every frame, with no drift over time. The standards allow small rounding differences |
| Decoded lossless sound | Every sample is identical |
| Decoded AAC, AC-3, E-AC-3, DTS, Opus, MP3, Vorbis | The difference is at least 50 dB below the signal after alignment. Total length is within one codec frame |
| Encoded sound | Both outputs are decoded and compared with the source. No frequency band below 15 kHz is more than 3 dB off. The owner listens to 10 blind pairs |
| Encoded video | File size at equal quality (BD-rate, PSNR and SSIM) is within the stage's limit |
| Sound and picture together | Offset is within 15 ms of FFmpeg's, at the start, middle and end |
| Inspection | Every field Monarr reads is equal, or the difference is listed and explained |
| Damaged files | Same verdict as FFmpeg: good, damaged or cut short |

Match the settings before comparing. FFmpeg applies Dolby dynamic range control by default, so use `-drc_scale 0`, and compare AC-3 and E-AC-3 before mixing down to stereo.

**Test sets**

- **Generated.** Clips made by FFmpeg from its test sources: every supported codec, container, frame rate, channel layout and bit depth, plus the cases in [Known traps](#known-traps). Commit the script and hashes. Commit clips only when small.
- **Library.** A random sample of the owner's files, read in place with the owner's permission. Take a new sample each stage.
- **Damaged.** Generated clips that are cut short, have flipped bits, missing parts or false lengths.
- **Public conformance.** Published test streams for each format, downloaded with the owner's permission and never committed.

A comparison that tests nothing is worse than none. Every run must fail if its file count, decoded frame count or accepted-file count is below the expected minimum.

## Stages

Each stage lands on its own branch in small, reviewed commits. Every stage must also pass all [verification gates](../CONTRIBUTING.md#verification-gates).

### Stage 0 · Proof

**Question:** does OxideAV do what it claims, on real files, on the target server?

1. Create `tools/media-proof`, outside the main workspace so Monarr's lock file does not change.
2. Add the stage 0 packages. Record download size, build time, binary size, total dependencies and every use of `unsafe` in them and in their dependencies.
3. Build for macOS and for `x86_64-unknown-linux-musl`. Confirm the Linux build is static.
4. Write the comparison tool and the generated test set.
5. Decode the picture and first sound track of at least 300 library files and compare them. Report H.264 separately from the few AV1 files, which stage 0 does not decode.
6. For the same files, copy H.264 and convert sound to AAC in fragmented MP4. Decode the result with FFmpeg and compare.
7. Measure speed and peak memory on the target server at low priority with one, two and four threads: H.264 decoding, E-AC-3 5.1 to AAC stereo, and H.264 encoding at 720p and 1080p.
8. Feed the readers damaged files for at least 8 hours and count crashes, hangs and memory growth.

**Exit check**

- At least 98% of supported files pass, and every failure is explained.
- No crash, hang or runaway memory use on whole files. Each problem with a damaged file is listed with its cause.
- E-AC-3 5.1 to AAC stereo runs at 20 times playback speed or faster on two threads.
- A written recommendation to go on or stop, with the results.

**Stop** if more than 2% of files fail and the fixes are not small. Keep FFmpeg and record why.

### Stage 1 · Foundation

1. Create `monarr-engine`, the `native-media` feature, the versioned job format and the `media-worker` command.
2. Build the timeline: exact fractions for time, never floating point. Handle start offsets, edit lists, sound encoder delay, B-frame order and timestamp wrap-around in one place.
3. Build the limits, cancellation and cleanup, using the existing admission controller and child tracking.
4. Add the per-job switch, `compare` mode, and counters for runs, differences, fallbacks and failures.
5. Add the parity scoreboard: a generated table of formats and filters from the reference FFmpeg build against what the engine has *proven*. Generate it from test results, never by hand.

**Exit check**

- Tests kill, hang, over-fill and crash the worker at each step. Monarr keeps serving, reports the failure and leaves no process or file behind.
- A job format from a newer version is refused.
- With every switch on `ffmpeg`, behaviour and API responses are unchanged.

### Stage 2 · Inspection and playback

This stage covers about 99% of the sampled library.

1. **Inspect.** Produce every FFprobe field Monarr uses. Run in `compare` mode over the whole library before switching.
2. **Package.** Read Matroska, MP4 and MPEG-TS. Copy H.264 and H.265 into fMP4 or TS segments. Write HLS playlists with accurate durations.
3. **Sound.** Convert AAC, AC-3, E-AC-3, DTS and Opus to stereo AAC with correct downmixing and no clipping. Keep the original when the client can play it.
4. **Seek by copying.** Start from the key frame before the requested point and tell the player the exact offset. Do not re-encode the picture. This fixes the problem described in [Evidence](#what-monarr-does-today).
5. **Drop start-up pacing.** Produce the first segments immediately, then stay a limited distance ahead of the viewer. Keep the session storage limit.
6. **Progressive MP4** through the same code.

**Exit check**

- 1,000 library files play from the start, from the middle and after five random seeks, in WebKit and Chrome.
- The first segment is ready in under 1 second for 95% of starts and seeks that copy the picture, measured on the target server.
- Sound and picture stay within 15 ms of FFmpeg's offset.
- All existing playback tests pass with the engine, including access removal, file replacement, session limits and slow clients.
- Two sessions use no more processor time and memory than FFmpeg does for the same work.

### Stage 3 · Sound jobs and damage checks

1. PCM extraction for subtitle timing, captions and the spoken-language check. Reproduce the resampling, band filter and gap filling that `audio_sync.rs` asks for.
2. Embedded text subtitles to SRT, including ASS and MP4 text.
3. Full decoding for damage checks, with the position of the first fault.
4. The single-track fingerprint. Existing stored hashes must stay valid, so prove equality before switching.
5. Add H.265, AV1, VP9, MPEG-2, MP3, FLAC and Vorbis reading.

**Exit check**

- Subtitle timing reaches the same decision as FFmpeg on every test file, and offsets are within 50 ms.
- Damage checks find every damaged file FFmpeg finds, in generated and library samples. Extra findings are checked by hand and are real.
- No good file is reported as damaged in 2,000 library files. This matters most, because a false report could lead to a file being replaced.
- Re-encoded files are still checked by FFmpeg until stage 6 passes.

### Stage 4 · Video conversion

1. H.264 encoding for playback, with bitrate limits that fit the session storage limit.
2. Resizing, cropping, 10-bit to 8-bit conversion and correct colour information.
3. Deinterlacing. OxideAV has no video deinterlacer, so write one from published methods.
4. HDR to normal colour for HDR10 and HLG. For Dolby Vision, use the compatible base layer where there is one and refuse clearly where there is not.
5. Burned-in image subtitles (PGS, VobSub) where a client cannot show them.

**Exit check**

- 1080p at 24–30 frames per second converts at 1.5 times playback speed or faster on the target server, using at most half its threads.
- File size at equal quality is within 10% of FFmpeg's `libx264` `veryfast` output.
- The owner approves a side-by-side set for deinterlacing, HDR and subtitles.
- If the speed check fails, keep FFmpeg for video conversion and carry on with later stages that do not depend on it.

### Stage 5 · Live TV

1. Live MPEG-TS and HLS input, using the existing playlist follower. Handle missing data, clock jumps, programme changes, advert breaks and reconnects.
2. Output as TS, HLS and low-latency fragmented MP4.
3. Recording to MKV or MP4 with rebuilt timestamps.
4. Scheduled channels that join at the exact offset and switch programmes without a gap.
5. Broadcast captions, and native equivalents for the allowed custom options.

**Exit check**

- A 72-hour run with several channels, forced disconnects and viewers joining and leaving. Sound and picture drift stays under 40 ms and memory stays flat.
- 100 recordings, including interrupted ones. None is lost, and each plays from start to finish.
- A timestamp wrap-around (about every 26.5 hours in MPEG-TS) passes unnoticed.
- Existing live TV, recording and channel tests pass with the engine.

### Stage 6 · Re-encoding and graphics

1. Software H.264, H.265, AV1 and VP9 for the recipes in `tdarr.rs`. Keep every other track, chapter, attachment and tag.
2. Resume after a restart from the last finished section.
3. Check each result by decoding it fully with a decoder other than the encoder's own.
4. **Graphics chip.** The static binary cannot load drivers. Build a small separate helper that only passes frames to VA-API, with the same limits as the worker. OxideAV cannot encode through VA-API, so that part is new work.
5. NVENC and VideoToolbox follow only if someone uses them. Until then, those settings must fail clearly.

**Exit check**

- File size at equal quality is within 5% of FFmpeg with the matching encoder and preset.
- 200 re-encoded library files, written to scratch and never published, pass the full check with every track intact.
- Killing the job at 20 random points always ends in a correct file or a clean resume.
- With the graphics helper missing, broken or refused, software conversion still works.

### Stage 7 · Remove FFmpeg

1. Stop `yt-dlp` needing FFmpeg: download picture and sound separately and join them with Monarr's own muxer. List every `yt-dlp` feature that is lost and get the owner's agreement.
2. Update the startup check, settings, documentation and example configuration. Old FFmpeg settings must be ignored with a clear message.
3. Run with every job on `native` for 30 days, with FFmpeg still installed.
4. Build an image without FFmpeg. Keep the previous image for rollback.

**Exit check**

- 30 days in a row with no fallback and no unexplained difference. Any fallback restarts the count.
- The whole [first library acceptance](ROADMAP.md#first-library-acceptance) passes on the image without FFmpeg.
- Rolling back to the previous image is rehearsed and works.

### Stage 8 · Everything else

Work down the scoreboard, most likely formats first:

1. TrueHD, DTS-HD, VC-1, WMV, WMA, ALAC, ASF, MPEG program streams
2. MPEG-4 Part 2, DV, DNxHD, ProRes, RealVideo, AIFF, CAF, MXF
3. Dolby Vision conversion, more network protocols, common FFmpeg filters
4. Everything left, by number of public test files

A format counts as done when every public test file for it passes. Where no public specification exists, mark it "blocked: no specification" and move on.

**Refresh the reference** for each FFmpeg release so that new gaps appear on the scoreboard.

## Better than FFmpeg

Build these where the stage already touches the code. Each needs its own measurement.

| Improvement | Target | Stage |
|---|---|---|
| Fast start and seek | Under 1 second, against about 4.2 seconds recorded today | 2 |
| Seek without re-encoding | No picture conversion when the format is already playable | 2 |
| Read once, use many times | Damage check, subtitle timing and thumbnails from one pass over the file | 3 |
| Exact damage reports | Time and position of each fault, and whether playback can continue | 3 |
| Resumable conversion | At most one section repeated after a restart | 6 |
| Memory safety | No `unsafe` in the format readers, or a recorded reason for each use | 0 onwards |

## Known traps

Each needs a generated test before the stage that touches it is done.

- **Timing:** variable frame rate; B-frames with negative decode times; Matroska's millisecond rounding; MPEG-TS wrap-around at 33 bits; edit lists; AAC encoder delay.
- **H.264:** key frames that are not clean starting points; open groups of pictures; settings that change mid-stream; interlaced frames and fields; missing cropping or colour information.
- **Sound:** E-AC-3 with extra substreams for 7.1 and Atmos; dynamic range control; sound that starts late or has gaps; channel layouts that change mid-file.
- **Subtitles:** more than 30 tracks in one file; overlapping cues; ASS styling; text that is not UTF-8.
- **HLS:** the declared maximum duration must cover the longest segment; every segment must start on a key frame; playlists must be replaced in one step; players cache old playlists.
- **Live:** programme tables that change; clock jumps; duplicate or missing packets; a source that sends data but no key frames.
- **Files:** wrong extensions; more than 4 GiB; an index at the end, damaged or missing; files that change while being read.

## Risks and stop rules

| Risk | Response |
|---|---|
| Too much outside code to review by hand | Isolation, damaged-file testing and comparison carry the trust. Never move format readers into the main process |
| One maintainer, early versions | Exact versions, one interface, and copying a package in when needed |
| Claims do not hold on real files | Stage 0 tests them before Monarr changes |
| Software video is too slow | Stage 4 has its own exit check. About 1% of the sampled files need it |
| Work never ends | Stages 2, 3 and 5 are useful alone. The owner can stop after any stage with FFmpeg handling the rest |
| Patents | H.264, H.265, AAC and Dolby formats may need licences whatever the code's origin. The owner should get legal advice before distributing builds that include them |

Stop and report to the owner if a stage misses the same exit check three times, if fixing it means rewriting a whole format reader, or if an original file is ever changed.

## Owner decisions

| Decision | Needed by | Recommendation |
|---|---|---|
| Allow the stage 0 downloads and a low-priority, read-only test on the server | Stage 0 | Yes |
| Continue after the proof | End of stage 0 | Follow the exit check |
| Who listens to and looks at the comparison sets | Stage 2 | The owner |
| Give the container access to the graphics chip | Stage 6 | Only if software is too slow |
| Which `yt-dlp` features may be dropped | Stage 7 | Decide from the list |
| Legal advice on patents | Before builds are distributed | Yes |
| How far to take stage 8 | After stage 7 | Review the scoreboard twice a year |

## Progress

Update this table in the same commit as the work. Link results. Record failures too.

| Stage | Status | Commit | Results |
|---|---|---|---|
| 0 · Proof | Local comparison available | Working tree | [Release benchmark](MEDIA_BENCHMARK.md) uses synthetic 360p and 1080p files. Matched-quality speed and target NAS checks remain open. |
| 1 · Foundation | Partial | Working tree | [Shared Rust codecs and clock](../crates/monarr-probe/src/clock.rs) plus bounded same-binary verification and conversion workers. |
| 2 · Inspection and playback | Partial | Working tree | [HLS and progressive MP4](NATIVE_PLAYBACK.md) including a two-hour timestamp comparison. Broader device coverage remains open. |
| 3 · Sound jobs and damage checks | Partial | Working tree | [Native extraction and full decode](NATIVE_MEDIA.md), MP3 and AAC M4B sample proofs, single-track Matroska audio hashes, FLAC/MP3/PCM Matroska sound, text and audio subtitle timing. Unsupported codecs alone cannot establish damage. |
| 4 · Video conversion | Partial | Working tree | [CPU conversion and selection](NATIVE_MEDIA.md#queued-conversion) for supported streams. Picture quality, speed, HDR, uncommon formats and filters still have gaps. |
| 5 · Live TV | Partial | Working tree | [Native TS, HLS, recording and virtual channels](NATIVE_DVR.md). Complex and unsupported network streams still use FFmpeg. |
| 6 · Re-encoding and graphics | Partial | Working tree | Rust software encoders, staged publication and reversal. Explicit hardware work still uses FFmpeg. |
| 7 · Remove FFmpeg | Optional build | Working tree | [Single-executable image](OPERATIONS.md#single-executable-image) or a standard build with `MONARR_FFMPEG=false`. The default image retains FFmpeg for compatibility. |
| 8 · Everything else | Open | – | General CLI, device and codec parity has not been established. |
