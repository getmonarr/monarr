# Play a movie in the browser

[Documentation](README.md) · [Live TV and DVR](NATIVE_DVR.md) · [Media commands](NATIVE_MEDIA.md#local-media-and-book-commands)

Monarr can send a film to a browser without launching FFmpeg. First it asks what the player can handle. If the picture already works, Monarr keeps it. If only the sound is incompatible, it can turn that sound into stereo AAC. When the picture needs resizing or conversion, Monarr can also create H.264 video as the player watches. No second full movie is stored.

## Check a playback session

Start with a short video and the device you plan to use. Choose the audio track, turn captions on, then seek to a point between keyframes. Check sound, picture and caption timing after the seek. If playback fails, use the point of failure to narrow the cause.

| Symptom | Check first |
| --- | --- |
| The original file plays but a seek fails | A seek between keyframes may require transcoding permission and a supported decoder. |
| The picture plays with the wrong audio | Compare the container stream index with the audio-only position in [media info](#http-examples). |
| A caption loses styling | The browser receives text as WebVTT. [ASS and SSA conversion](#captions) preserves dialogue and line breaks. |
| Playback never starts | Check [session limits](#resource-limits-and-cleanup), free space and the configured encoder. An unavailable fallback can prevent playback. |

## Delivery choices

| Request | Native behavior |
| --- | --- |
| Direct play | Send the original file with HTTP range support. |
| HLS with fragmented MP4 | Send an initialization segment and numbered media segments. Compatible AVC, HEVC or AV1 video and AAC audio can retain their original compressed samples. |
| HLS with MPEG-TS | Package H.264 and AAC-LC into 188-byte transport packets. Each segment includes program tables. Continuity counters carry across segment boundaries. |
| Progressive MP4 | Send the same initialization segment and fragments through a single response, preparing the next fragment on demand. |

The server uses the authenticated file handle and the requested audio track throughout playback. It checks the source revision, client capabilities and HLS space budget before serving the output. MP4 and Matroska inputs with one supported video track qualify. WebM uses the Matroska reader. Video-only files work through both HLS formats and progressive MP4. Their initialization data and transport tables advertise just the picture track.

### Sound and picture

- The audio converter accepts supported layouts of AC-3, E-AC-3, DTS core, AAC and Opus. It sends two-channel AAC-LC. A player that accepts the original AAC can avoid conversion. Matroska playback also supports FLAC (16 or 24 bits), MP3 with a standard frame header, and mono or stereo integer PCM (16, 24 or 32 bits, little-endian). Decoding checks FLAC frame checksums, MP3 frame lengths and complete PCM sample groups.
- The software video path accepts supported SDR H.264, HEVC, VP9 and AV1 streams. It can [map tagged PQ and HLG to SDR](NATIVE_MEDIA.md#hdr-to-sdr) when converting HDR input. It encodes H.264 at a size within the client's limits and sets a bitrate target from the session budget and client profile. The target does not guarantee a ceiling on every individual frame.
- A seek to a keyframe can reuse compressed video. For an in-between seek the software path decodes from a preceding keyframe, discards unneeded pictures and starts output at the requested time. This requires permission to transcode and a supported software decoder.
- Explicit hardware encoder selections keep the hardware path for video encoding. Progressive playback can retry in software only when hardware fallback is enabled and a device initialization error occurs before output starts. A fixed command prefix keeps the configured external producer.
- Monarr can still fall back to the configured encoder for unsupported inputs, complex edits, unsupported transforms, other HDR formats or a startup timeout. If that encoder is unavailable, the request fails. An error after output starts ends the stream.

### Timing over a full movie

Each track uses its own clock. Fragmented MP4 carries a 64-bit decode position for each track in every fragment. The transport writer converts each absolute presentation and decode timestamp to the 90 kHz MPEG clock. The HLS playlist rounds each absolute boundary to microseconds and subtracts neighboring boundaries to get the displayed segment lengths. Rounding errors therefore stay at a boundary instead of adding up across the film.

AAC-LC sends blocks of 1,024 samples. Converted audio keeps one sample counter throughout the session. A block crossing a segment boundary stays whole. The next segment continues at the following block. The final block can contain padding and a seek into copied audio can leave a fraction of a block before the first timestamp. Those offsets are separate from accumulated clock drift. The source can also contain its own timing differences.

An accelerated check packaged a two-hour 24000/1001 fps film with 44.1 kHz AAC into 2,432 fragments. An independent parser compared all 172,627 video and 310,079 audio samples with the source. All fragmented MP4 sample durations matched. The largest cumulative playlist error was 0.334 microseconds or less. The largest MPEG-TS timestamp error was under 5.56 microseconds. The source's last picture ended 15.54 milliseconds before the end of the audio, and that difference was preserved. The check skipped real-time pacing.

## Captions

Media info and `GET /media/Videos/ID/subtitles` list text tracks. Existing sidecar SRT and WebVTT tracks keep their ordering. ASS and SSA sidecars follow them, then supported embedded Matroska text and MP4 timed text. Request the returned track URL to receive WebVTT. The handler checks access and revalidates the file revision after reading. The text limit is 4 MiB.

ASS and SSA conversion preserves dialogue and line breaks while discarding font styles, positioning, animations and vector drawings. MP4 timed text omits binary styling records. Bitmap subtitles and subtitle burn-in are outside this text-track path.

## HTTP examples

Use normal playback credentials and replace `ID` with the media file ID. To choose another audio stream, set `audio_stream_index` to its container index from media info or `audio_ordinal` to its zero-based position among audio tracks. If both are supplied, they must refer to the same track. HLS keeps the track across seeks. The same selectors work as query parameters for progressive MP4.

```http
POST /media/Videos/ID/hls/start
Content-Type: application/json

{"position_secs":0,"capabilities":{"supports_hls_fmp4":true,"supports_mse_hls":true}}
```

Read the returned `master_url` with the same credentials. Fragmented MP4 playlists reference `init.m4s` and numbered `.m4s` files. Set `supports_hls_fmp4` to `false` for the MPEG-TS profile, whose playlists reference `.ts` files.

Send `POST /media/hls/sessions/SESSION/seek` with JSON such as `{"position_secs":60}`. A successful seek returns a replacement session ID. Use that ID for `POST /media/hls/sessions/SESSION/stop`.

For progressive playback, request `GET /media/Videos/ID/stream?mode=transcode&start=0`. Add `&max_height=720` to limit the height. The response is private and uncached. The `progressive_play_url` in media info and the progressive-only response to HLS startup both carry the requested audio selection and size limits. An HLS fallback URL also preserves the requested start position.

## Resource limits and cleanup

Native playback shares the server's admission limits with the external producer. The reader needs positional file reads. It accepts up to 600,000 samples per indexed track, 12 hours of media and 50,000 fragments. The sample limit can be reached sooner for high frame rates and long audio tracks. The server aims for roughly two-second fragments that begin on keyframes and declines fragments longer than 12 seconds or larger than 16 MiB.

The server prepares the first fragment before publishing anything, with a 12-second startup deadline. HLS allows 30 seconds to produce each following fragment and the progressive response has a 60-second idle timeout. HLS paces output with an eight-second head start. It preflights the session's disk budget, publishes up to 30 entries and retains three additional older segments for clients reloading a playlist. Files become visible by atomic rename.

Dropping a progressive response cancels further work. Stopping, replacing or expiring an HLS session cancels its producer and removes the session directory.

## Focused verification

Run `cargo test --locked -p monarr-mediaserver --lib native_packet_copy_router`. These checks use an unavailable FFmpeg executable for authenticated playback. They cover HLS and progressive delivery, text tracks, real surround sound conversion, seeking, resizing, cancellation, cleanup and two-hour clock arithmetic. On Unix, a small shell stand-in also checks that a rejected native input reaches the fallback through the original descriptor.

The short Matroska fixture in `crates/monarr-mediaserver/tests/fixtures/surround.mkv` contains 0.8 seconds of synthetic 128×96 test video at 10 fps and six generated tones encoded as 48 kHz E-AC-3. It has keyframes 0.4 seconds apart and a second 44.1 kHz mono AAC track to verify audio selection. The neighboring `gray-video.mp4` contains only the picture track from the repository's `gray-silence.mp4` sample. No external media tool is required to use either fixture.

To reproduce the separate long timing check, this optional reference command generates the synthetic source. FFmpeg was used only to create the input. The playback module packaged it in Rust. The unusual 71-frame keyframe interval makes every full segment a fractional number of microseconds.

```sh
ffmpeg -nostdin -v error \
  -f lavfi -i 'color=c=gray:size=32x32:rate=24000/1001' \
  -f lavfi -i 'anullsrc=r=44100:cl=stereo' -t 7200 \
  -c:v libx264 -preset ultrafast -crf 38 -g 71 -sc_threshold 0 -threads 1 \
  -c:a aac -b:a 64k -movflags +faststart long-playback.mp4
```
