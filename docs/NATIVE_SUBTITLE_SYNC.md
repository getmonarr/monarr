# Adjust subtitle timing

[Documentation](README.md) · [Generate captions from audio](NATIVE_SPEECH.md) · [Playback captions](NATIVE_PLAYBACK.md#captions)

Open **Subtitles** on a title, choose a video or episode and expand **Manage** on the separate subtitle file. Keep a backup before choosing **Adjust timing**. Monarr compares when lines appear with a text track in the same file or with activity in the soundtrack. Strong matches change timestamp tokens only. If the evidence is weak, the file stays as it was. No ALASS, ffsubsync, FFmpeg or ffprobe process runs for subtitle sync.

## Check the result

Wait for the job to finish. Look for `synced` in the completed job and compare the dialogue at the opening, after a scene change and near the end. A good match at the opening alone can hide a different cut or frame rate.

| History result | Next step |
| --- | --- |
| `rust_ref` or `rust_audio` | Confirm the reported method and listen at several points. `sync_offset_ms` describes only the opening offset. |
| `none` | Check the available text reference and selected mode. Consider audio matching if no suitable reference exists. |
| `failed` | Inspect the reason, source revision and [format limits](#limits-and-safety) before retrying. Preserve manual edits. |

## Configuration

Edit the existing section in `monarr.toml`. The default below uses text matching only.

```toml
[arr.subtitles]
sync_mode = "auto"
allow_audio_sync = false
sync_timeout_secs = 120
sync_max_offset_secs = 60
```

| Mode | Behavior |
| --- | --- |
| `auto` | Try a text reference first. Set `allow_audio_sync = true` to try native audio if no usable embedded reference exists. |
| `rust_ref` | Require an embedded or supplied text reference. |
| `rust_audio` | Match against native audio only. A request may include an absolute `audio_stream_index` starting at zero. |
| `disabled` | Leave timestamps alone. |

Restart after changing these settings so queue workers use the new values. The previous `allow_ffsubsync` key maps to `allow_audio_sync`. Legacy `alass` or `alass_only`, and `auto` with a nonempty `alass_bin`, select native automatic matching including audio unless the new flag explicitly disables it. Monarr discards the path. Legacy `ffsubsync` or `ffsubsync_opt_in` maps to `rust_audio` when opted in and `disabled` otherwise. The memory gate blocks audio when the detected container limit is below 512 MiB. Reference matching remains available.

## What changes

- The text engine compares activity across languages. It selects a unique suitable embedded text track using language, forced and hearing-impaired flags and default disposition. Audio selection excludes commentary, descriptive tracks and effects-only mixes. A wrong explicit stream never falls back to another.
- A single clock can correct a constant delay, exact conversions among 23.976, 24 and 25 fps, or a supported measured rate within 5%. The audio engine compares 50 ms windows of speech-band energy. Music, crowd noise or silence may leave too little evidence.
- A change of edition can require a different correction after a break. Monarr accepts up to 12 sections only with at least five consecutive distinctive cues spanning 12 seconds per section, agreement within 100 ms at both ends of each cue, and strong overlap. A reference can contain extra lines between runs. The engine never invents or removes dialogue. Short or ambiguous sections can prevent a correction.
- `sync_offset_ms` reports the opening clock offset. Later corrections can vary with rate or section. History reports `rust_ref`, `rust_audio`, `none` or `failed`. Check the completed job’s `synced` field. A queued request alone confirms no change.

## Limits and safety

Use complete SRT in UTF-8 or BOM-marked UTF-16, or standalone UTF-8 WebVTT. The native parser preserves cue text, settings, identifiers, line endings and byte order. It limits input to 4,096 cues and six hours. Audio matching also limits text to 1 MiB and requires at least five distinct nonoverlapping cues with pauses. The offset search covers up to one minute in either direction. Every edited timestamp must satisfy the configured maximum shift. Unsupported formats and image-only tracks cannot supply text references.

A shared permit limits concurrent work. The timeout covers selection, extraction and matching. Only the caller can publish a result. Track identity, the original sidecar and the media revision are checked again before installation. Queued work also checks its claim. A stale claim or an intervening manual edit prevents replacement.

If you edit a subtitle after Monarr records its digest, another sync request leaves your edit intact and never enters the queue. The track endpoint returns HTTP 409. The older `POST /api/v1/subtitles/sync` endpoint reports the same conflict as HTTP 403. Keep managing the edited file on disk or restore the saved version before using sync again.

## Recovering older subtitle jobs

The daemon and the [offline recovery example](../crates/monarr-postprocess/examples/refresh_legacy_subtitles.rs) inspect the actual container in Rust. The example still accepts `--ffprobe-bin` for older scripts. It ignores that path and `MONARR_REFRESH_FFPROBE_BIN`. Incomplete track inventories and unknown audio languages leave jobs on hold.

For an offline check, stop Monarr, use the private queue and a read-only library, then run the example with `--check` and the selected file receipts on standard input. It rehearses recovery on a disposable copy. Use `--check-trusted` only with independently verified receipts for missing revisions. The corresponding `--apply` and `--apply-trusted` options save changes to the queue and media cache. The example never contacts subtitle providers or modifies sidecars.

## Focused verification

```sh
cargo test --locked -p monarr-core --lib subtitle_sync
cargo test --locked -p monarr-postprocess --features subtitles --lib sync
cargo test --locked -p monarr-postprocess --example refresh_legacy_subtitles
python3 scripts/verify_subtitle_sync.py --binary /absolute/path/to/monarr
```

The optional daemon check creates a disposable library, writes a 24-second PCM fixture and runs Monarr with an empty executable directory on `PATH`. It checks an authenticated queued correction of +1,250 ms, the installed file, revision guards, history and the recorded digest. Python is only needed to run that check.
